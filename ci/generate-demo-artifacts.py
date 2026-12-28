#!/usr/bin/env python3
"""Generate and validate deterministic interactive demo artifacts for Trout.

Produces a versioned, deterministic JSON bundle covering three core Trout demos:
1. `budget`: 3-valued formal contract verification (proven vs. refuted V0101/V0104).
2. `pool`: exact `@stack` pool byte-overhead sweep (16, 24, 25, 64, 256 bytes).
3. `scope`: seeded virtual-time `async scope` cancellation and reclaim trace (seed 42).
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SCHEMA_VERSION = "1.0"
POOL_SLICE_OVERHEAD_BYTES = 16
POOL_PAYLOAD = "Trout #42"
POOL_PAYLOAD_BYTES = len(POOL_PAYLOAD.encode("utf-8"))
POOL_MINIMUM_CAPACITY_BYTES = POOL_SLICE_OVERHEAD_BYTES + POOL_PAYLOAD_BYTES
POOL_CAPACITIES = (16, 24, 25, 64, 256)
SCOPE_SEED = 42
SCOPE_SEED_HEX = f"0x{SCOPE_SEED:x}"

NON_DETERMINISTIC_TIMING_KEYS = frozenset({"compile_us", "run_us", "duration_us"})


BUDGET_VARIANTS: tuple[dict[str, str], ...] = (
    {
        "id": "spend_valid",
        "title": "Valid spend(10) call",
        "description": (
            "Call site spend(10) satisfies req left >= 1 and body left - 1 "
            "formally proves ens ret >= 0; native execution prints 9."
        ),
        "source": (
            "pub fn spend(left: i64) -> i64\n"
            "  req left >= 1\n"
            "  ens ret >= 0\n"
            "{\n"
            "    left - 1\n"
            "}\n"
            "\n"
            "pub fn main() -> i64 ! IO {\n"
            "    println(spend(10))\n"
            "    0\n"
            "}\n"
        ),
    },
    {
        "id": "spend_zero_callsite",
        "title": "Refuted call site spend(0) (V0101)",
        "description": (
            "Call site spend(0) violates req left >= 1; verifier refutes main "
            "with code V0101 and validated counterexample left = 0, blocking execution."
        ),
        "source": (
            "pub fn spend(left: i64) -> i64\n"
            "  req left >= 1\n"
            "  ens ret >= 0\n"
            "{\n"
            "    left - 1\n"
            "}\n"
            "\n"
            "pub fn main() -> i64 ! IO {\n"
            "    println(spend(0))\n"
            "    0\n"
            "}\n"
        ),
    },
    {
        "id": "spend_bad_body",
        "title": "Refuted postcondition body left - 2 (V0104)",
        "description": (
            "Body left - 2 violates ens ret >= 0 under req left >= 1; verifier "
            "refutes spend with code V0104 and validated counterexample left = 1, "
            "ret = -1, blocking execution."
        ),
        "source": (
            "pub fn spend(left: i64) -> i64\n"
            "  req left >= 1\n"
            "  ens ret >= 0\n"
            "{\n"
            "    left - 2\n"
            "}\n"
            "\n"
            "pub fn main() -> i64 ! IO {\n"
            "    println(spend(10))\n"
            "    0\n"
            "}\n"
        ),
    },
    {
        "id": "spend_exact_debit",
        "title": "Strengthened exact-debit contract",
        "description": (
            "Strengthening spend with ens ret == left - 1 proves both postcondition "
            "clauses and the spend(10) call site; native execution prints 9."
        ),
        "source": (
            "pub fn spend(left: i64) -> i64\n"
            "  req left >= 1\n"
            "  ens ret >= 0\n"
            "  ens ret == left - 1\n"
            "{\n"
            "    left - 1\n"
            "}\n"
            "\n"
            "pub fn main() -> i64 ! IO {\n"
            "    println(spend(10))\n"
            "    0\n"
            "}\n"
        ),
    },
)


def pool_source(capacity: int) -> str:
    return (
        "use std::fmt\n"
        "\n"
        "pub fn format_tag(mut p: @stack, id: i64) -> Result[Str @p, PoolFull] ! Alloc(p) {\n"
        "    fmt::concat_u64(mut p, \"Trout #\", id)\n"
        "}\n"
        "\n"
        "pub fn main() -> i64 ! IO {\n"
        f"    pool p = StackPool::fixed({capacity})\n"
        "    match format_tag(mut p, 42) {\n"
        "        Ok(s) => {\n"
        "            println(s)\n"
        "            0\n"
        "        },\n"
        "        Err(_) => {\n"
        "            println(\"PoolFull\")\n"
        "            1\n"
        "        },\n"
        "    }\n"
        "}\n"
    )


SCOPE_SOURCE = (
    "use std::clock\n"
    "\n"
    "use std::net\n"
    "\n"
    "fn sleep_ms(ms: i64) -> Result[i64, net::NetError] ! Async, Clock {\n"
    "    let dur = match clock::duration_ms(ms) {\n"
    "        Some(d) => d,\n"
    "        None => return Err(net::Failed),\n"
    "    }\n"
    "    if !clock::sleep(dur).await {\n"
    "        return Err(net::Failed)\n"
    "    }\n"
    "    Ok(ms)\n"
    "}\n"
    "\n"
    "fn slow_worker(mut p: @stack) -> Result[i64, net::NetError] ! Async, Clock, Net, Alloc(p) {\n"
    "    let _sock = net::udp_bind(mut p, \"127.0.0.1:4207\")?\n"
    "    sleep_ms(200).await\n"
    "}\n"
    "\n"
    "fn failing_sibling(mut p: @stack) -> Result[i64, net::NetError] ! Async, Clock, Alloc(p) {\n"
    "    let _buf = match Bytes::try_alloc(mut p, 16, 0) {\n"
    "        Ok(b) => b,\n"
    "        Err(_) => return Err(net::Failed),\n"
    "    }\n"
    "    let _ = sleep_ms(5).await?\n"
    "    Err(net::Failed)\n"
    "}\n"
    "\n"
    "@sim_test\n"
    "fn scoped_cancel_and_reclaim() ! Async, Clock, Net {\n"
    "    let start = clock::now_ms()\n"
    "    pool p = StackPool::fixed(256)\n"
    "    let (mut left, mut right) = match p.try_split(128, 128) {\n"
    "        Ok(pair) => pair,\n"
    "        Err(_) => {\n"
    "            assert(false)\n"
    "            return\n"
    "        },\n"
    "    }\n"
    "    let mut tasks = TaskPool::fixed(2)\n"
    "    let joined = async scope(mut tasks) |s| {\n"
    "        let slow = s.spawn(slow_worker(mut left))\n"
    "        let fast_fail = s.spawn(failing_sibling(mut right))\n"
    "        s.try_join(slow, fast_fail).await\n"
    "    }\n"
    "    assert(match joined {\n"
    "        Ok(_) => false,\n"
    "        Err(_) => true,\n"
    "    })\n"
    "    assert_eq(clock::now_ms() - start, 5)\n"
    "    pool rebound = StackPool::fixed(128)\n"
    "    assert(match net::udp_bind(mut rebound, \"127.0.0.1:4207\") {\n"
    "        Ok(_) => true,\n"
    "        Err(_) => false,\n"
    "    })\n"
    "}\n"
)


def resolve_trout(explicit: str | None) -> Path:
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_file():
            raise FileNotFoundError(f"trout binary not found at {path}")
        return path
    default_bin = ROOT / "target/debug/trout"
    if default_bin.is_file():
        return default_bin.resolve()
    on_path = shutil.which("trout")
    if on_path:
        return Path(on_path).resolve()
    raise FileNotFoundError(
        f"trout binary not found at {default_bin} or on PATH (pass --trout <path>)"
    )


def run_trout(trout: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(trout), *args],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


def strip_timing_fields(value: Any) -> Any:
    """Recursively remove wall-clock timing fields so artifacts are deterministic."""
    if isinstance(value, dict):
        return {
            k: strip_timing_fields(v)
            for k, v in value.items()
            if k not in NON_DETERMINISTIC_TIMING_KEYS
        }
    if isinstance(value, list):
        return [strip_timing_fields(item) for item in value]
    return value


def strip_tmp_prefixes(value: Any, tmp: Path) -> Any:
    """Recursively normalize temporary directory prefixes to relative demo filenames."""
    prefixes: list[str] = []
    for candidate in (str(tmp), str(tmp.resolve())):
        with_sep = candidate.rstrip("/") + "/"
        if with_sep not in prefixes:
            prefixes.append(with_sep)
        if candidate not in prefixes:
            prefixes.append(candidate)

    def _clean(obj: Any) -> Any:
        if isinstance(obj, str):
            out = obj
            for prefix in prefixes:
                out = out.replace(prefix, "")
            return out
        if isinstance(obj, dict):
            return {k: _clean(v) for k, v in obj.items()}
        if isinstance(obj, list):
            return [_clean(item) for item in obj]
        return obj

    return _clean(value)


def parse_json_output(proc: subprocess.CompletedProcess[str], label: str) -> dict[str, Any]:
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"{label}: expected JSON stdout (exit {proc.returncode}): {exc}\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        ) from exc
    if not isinstance(data, dict):
        raise RuntimeError(f"{label}: expected JSON object, got {type(data).__name__}")
    return strip_timing_fields(data)


def check_canonical_format(trout: Path, file_path: Path, variant_id: str) -> None:
    fmt = run_trout(trout, "fmt", "--check", str(file_path))
    if fmt.returncode != 0:
        raise RuntimeError(
            f"{variant_id}: embedded source is not canonically formatted (`trout fmt --check` failed):\n"
            f"{fmt.stderr}{fmt.stdout}"
        )


def collect_run_result(
    trout: Path, file_path: Path, verified: bool, variant_id: str
) -> dict[str, Any]:
    proc = run_trout(trout, "run", "--json", str(file_path))
    if not verified:
        return {
            "blocked_by_verification": True,
            "exit_code": proc.returncode,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
        }
    parsed = parse_json_output(proc, f"{variant_id} run")
    return {
        "blocked_by_verification": False,
        "backend": parsed.get("backend"),
        "exit_code": parsed.get("exit_code", proc.returncode),
        "stdout": parsed.get("stdout", ""),
        "stderr": parsed.get("stderr", ""),
    }


def generate_bundle(trout: Path) -> tuple[dict[str, Any], str]:
    version_proc = run_trout(trout, "--version")
    if version_proc.returncode != 0:
        raise RuntimeError(
            f"trout --version failed (exit {version_proc.returncode}): {version_proc.stderr}"
        )
    trout_version = version_proc.stdout.strip()

    with tempfile.TemporaryDirectory(prefix="trout_demo_artifacts_") as tmp_dir:
        tmp = Path(tmp_dir)

        # 1. Budget demo variants
        budget_results: list[dict[str, Any]] = []
        for spec in BUDGET_VARIANTS:
            vid = spec["id"]
            src_path = tmp / f"{vid}.tr"
            src_path.write_text(spec["source"], encoding="utf-8")
            check_canonical_format(trout, src_path, vid)

            verify_proc = run_trout(trout, "verify", "--strict", "--json", str(src_path))
            verify_json = parse_json_output(verify_proc, f"{vid} verify")
            run_result = collect_run_result(
                trout, src_path, bool(verify_json.get("verified")), vid
            )
            budget_results.append(
                {
                    "id": vid,
                    "title": spec["title"],
                    "description": spec["description"],
                    "source": spec["source"],
                    "verify_exit_code": verify_proc.returncode,
                    "verify": verify_json,
                    "run": run_result,
                }
            )

        # 2. Pool capacity sweep
        pool_results: list[dict[str, Any]] = []
        for cap in POOL_CAPACITIES:
            vid = f"pool_{cap}"
            fits = cap >= POOL_MINIMUM_CAPACITY_BYTES
            src = pool_source(cap)
            src_path = tmp / f"{vid}.tr"
            src_path.write_text(src, encoding="utf-8")
            check_canonical_format(trout, src_path, vid)

            verify_proc = run_trout(trout, "verify", "--strict", "--json", str(src_path))
            verify_json = parse_json_output(verify_proc, f"{vid} verify")
            run_result = collect_run_result(
                trout, src_path, bool(verify_json.get("verified")), vid
            )
            pool_results.append(
                {
                    "id": vid,
                    "title": f"@stack capacity {cap} bytes",
                    "description": (
                        f"Allocates \"{POOL_PAYLOAD}\" ({POOL_PAYLOAD_BYTES} bytes + "
                        f"{POOL_SLICE_OVERHEAD_BYTES}-byte header = {POOL_MINIMUM_CAPACITY_BYTES} bytes) "
                        f"in StackPool::fixed({cap}); "
                        + ("succeeds and prints \"Trout #42\"." if fits else "returns Err(PoolFull).")
                    ),
                    "capacity_bytes": cap,
                    "expected_outcome": "Ok" if fits else "PoolFull",
                    "source": src,
                    "verify_exit_code": verify_proc.returncode,
                    "verify": verify_json,
                    "run": run_result,
                }
            )

        # 3. Scope deterministic cancellation trace (seed 42)
        scope_id = f"scope_cancel_reclaim_seed_{SCOPE_SEED}"
        scope_path = tmp / f"{scope_id}.tr"
        scope_path.write_text(SCOPE_SOURCE, encoding="utf-8")
        check_canonical_format(trout, scope_path, scope_id)

        scope_verify_proc = run_trout(
            trout, "verify", "--strict", "--json", str(scope_path)
        )
        scope_verify_json = parse_json_output(scope_verify_proc, f"{scope_id} verify")

        scope_test_proc = run_trout(
            trout,
            "test",
            "--seed",
            str(SCOPE_SEED),
            "--trace",
            "--json",
            str(scope_path),
        )
        scope_test_json = parse_json_output(scope_test_proc, f"{scope_id} test")

        sim_proc = run_trout(trout, "sim", "--seed", str(SCOPE_SEED), "--json")
        sim_json = parse_json_output(sim_proc, "scope sim")

        bundle: dict[str, Any] = {
            "schema_version": SCHEMA_VERSION,
            "trout_version": trout_version,
            "demos": {
                "budget": {
                    "title": "Formal Budget Contracts",
                    "description": (
                        "Demonstrates Trout's 3-valued static contract verifier "
                        "(proven vs. refuted with validated counterexamples) on a bounded spend function."
                    ),
                    "variants": budget_results,
                },
                "pool": {
                    "title": "Stack Pool Capacity Sweep",
                    "description": (
                        "Demonstrates deterministic @stack pool byte accounting when allocating "
                        "the 9-byte string \"Trout #42\" via std::fmt::concat_u64(mut p, \"Trout #\", 42)."
                    ),
                    "byte_model": {
                        "element_type": "u8",
                        "size_of_bytes": 1,
                        "align_of_bytes": 1,
                        "align_padding_bytes": 0,
                        "pool_slice_overhead_bytes": POOL_SLICE_OVERHEAD_BYTES,
                        "payload": POOL_PAYLOAD,
                        "payload_bytes": POOL_PAYLOAD_BYTES,
                        "minimum_capacity_bytes": POOL_MINIMUM_CAPACITY_BYTES,
                        "formula": "layout_of[u8](9) == 25",
                        "formula_expanded": "align_up(size_of[u8] * 9, align_of[u8]) + (align_of[u8] - 1) + POOL_SLICE_OVERHEAD == 9 + 0 + 16 == 25",
                        "explanation": (
                            "Every slice, Bytes, or Str allocated in a @stack bump pool reserves "
                            "a 16-byte header (POOL_SLICE_OVERHEAD = 16) plus worst-case alignment "
                            "padding (align_of[u8] - 1 = 0) before its payload. Allocating the "
                            "9-byte string \"Trout #42\" requires layout_of[u8](9) == 25 bytes: "
                            "16-byte and 24-byte pools return Err(PoolFull), while 25-, 64-, and "
                            "256-byte pools succeed."
                        ),
                    },
                    "capacities_bytes": list(POOL_CAPACITIES),
                    "variants": pool_results,
                },
                "scope": {
                    "title": "Deterministic Async Scope Cancellation & Reclaim",
                    "description": (
                        "Demonstrates structured async scope with p.try_split and deterministic "
                        "virtual-time sibling cancellation (cancel -> acknowledge -> close -> reclaim) "
                        "replayed under fixed seed 42."
                    ),
                    "seed": SCOPE_SEED,
                    "seed_hex": SCOPE_SEED_HEX,
                    "variants": [
                        {
                            "id": scope_id,
                            "title": "Async scope try_split + sibling cancellation (seed 42)",
                            "description": (
                                "Splits a 256-byte @stack pool into two 128-byte sibling pools; "
                                "slow_worker binds a UDP socket and sleeps 200ms while failing_sibling "
                                "fails at 5ms, cancelling slow_worker, closing its socket, and "
                                "reclaiming the scope at virtual t = 5ms."
                            ),
                            "seed": SCOPE_SEED,
                            "source": SCOPE_SOURCE,
                            "verify_exit_code": scope_verify_proc.returncode,
                            "verify": scope_verify_json,
                            "test_exit_code": scope_test_proc.returncode,
                            "test": scope_test_json,
                        }
                    ],
                    "sim_runtime": sim_json,
                },
            },
        }
        return strip_tmp_prefixes(bundle, tmp), tmp_dir


def _assert(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


def _check_verify_summary_fields(verify: dict[str, Any], label: str) -> None:
    for field in (
        "verified",
        "reports",
        "symbols_with_obligations",
        "symbols_without_obligations",
        "total_obligations",
    ):
        _assert(field in verify, f"{label}: missing verify field `{field}`")
    for report in verify["reports"]:
        _assert("obligation_count" in report, f"{label}: report missing `obligation_count`")
        _assert("has_obligations" in report, f"{label}: report missing `has_obligations`")
        _assert(
            report["obligation_count"] == len(report["obligations"]),
            f"{label}: obligation_count mismatch for {report.get('symbol')}",
        )
        _assert(
            report["has_obligations"] == (report["obligation_count"] > 0),
            f"{label}: has_obligations mismatch for {report.get('symbol')}",
        )


def _report_by_symbol(verify: dict[str, Any], symbol: str, label: str) -> dict[str, Any]:
    for report in verify["reports"]:
        if report.get("symbol") == symbol:
            return report
    raise AssertionError(f"{label}: missing symbol `{symbol}` in verify reports")


def _assert_no_forbidden_keys(value: Any, path: str = "$") -> None:
    if isinstance(value, dict):
        for k, v in value.items():
            _assert(
                k not in NON_DETERMINISTIC_TIMING_KEYS,
                f"non-deterministic timing key `{k}` leaked at {path}.{k}",
            )
            _assert_no_forbidden_keys(v, f"{path}.{k}")
    elif isinstance(value, list):
        for idx, item in enumerate(value):
            _assert_no_forbidden_keys(item, f"{path}[{idx}]")


def validate_bundle(bundle: dict[str, Any], tmp_dir: str) -> None:
    _assert(bundle.get("schema_version") == SCHEMA_VERSION, "unexpected schema_version")
    _assert(
        isinstance(bundle.get("trout_version"), str)
        and bundle["trout_version"].startswith("trout "),
        f"unexpected trout_version: {bundle.get('trout_version')!r}",
    )

    _assert_no_forbidden_keys(bundle)
    serialized = json.dumps(bundle, sort_keys=True)
    _assert(tmp_dir not in serialized, f"temp directory path `{tmp_dir}` leaked into bundle")
    _assert(
        "trout_demo_artifacts_" not in serialized,
        "temp directory prefix `trout_demo_artifacts_` leaked into bundle",
    )

    demos = bundle["demos"]

    # 1. Budget invariants
    budget_variants = {v["id"]: v for v in demos["budget"]["variants"]}
    _assert(
        list(budget_variants.keys())
        == ["spend_valid", "spend_zero_callsite", "spend_bad_body", "spend_exact_debit"],
        f"unexpected budget variant ids: {list(budget_variants.keys())}",
    )

    # spend_valid
    sv = budget_variants["spend_valid"]
    _check_verify_summary_fields(sv["verify"], "spend_valid")
    _assert(sv["verify_exit_code"] == 0, "spend_valid: expected verify_exit_code == 0")
    _assert(sv["verify"]["verified"] is True, "spend_valid: expected verified == true")
    _assert(sv["verify"]["total_obligations"] >= 2, "spend_valid: expected >= 2 obligations")
    sv_spend = _report_by_symbol(sv["verify"], "spend", "spend_valid")
    sv_main = _report_by_symbol(sv["verify"], "main", "spend_valid")
    _assert(sv_spend["status"] == "proven" and sv_spend["obligation_count"] > 0, "spend_valid: spend must be proven")
    _assert(sv_main["status"] == "proven" and sv_main["obligation_count"] > 0, "spend_valid: main must be proven")
    _assert(sv["run"]["blocked_by_verification"] is False, "spend_valid: run should not be blocked")
    _assert(sv["run"]["exit_code"] == 0 and sv["run"]["stdout"] == "9\n", f"spend_valid: unexpected run {sv['run']}")

    # spend_zero_callsite
    sz = budget_variants["spend_zero_callsite"]
    _check_verify_summary_fields(sz["verify"], "spend_zero_callsite")
    _assert(sz["verify_exit_code"] != 0, "spend_zero_callsite: expected non-zero verify_exit_code")
    _assert(sz["verify"]["verified"] is False, "spend_zero_callsite: expected verified == false")
    sz_main = _report_by_symbol(sz["verify"], "main", "spend_zero_callsite")
    _assert(sz_main["status"] == "refuted", "spend_zero_callsite: main must be refuted")
    _assert(
        any(o.get("code") == "V0101" and o.get("status") == "refuted" for o in sz_main["obligations"]),
        f"spend_zero_callsite: expected refuted V0101 obligation, got {sz_main['obligations']}",
    )
    sz_ce = sz_main.get("counterexample") or {}
    _assert(sz_ce.get("validated") is True, f"spend_zero_callsite: counterexample must be validated: {sz_ce}")
    _assert(
        (sz_ce.get("inputs") or {}).get("left") == "0",
        f"spend_zero_callsite: expected counterexample left=0, got {sz_ce}",
    )
    _assert(sz["run"]["blocked_by_verification"] is True, "spend_zero_callsite: run must be blocked")
    _assert(
        sz["run"]["exit_code"] != 0 and "refusing to run unverified program" in sz["run"]["stderr"],
        f"spend_zero_callsite: unexpected run block output {sz['run']}",
    )

    # spend_bad_body
    sb = budget_variants["spend_bad_body"]
    _check_verify_summary_fields(sb["verify"], "spend_bad_body")
    _assert(sb["verify_exit_code"] != 0, "spend_bad_body: expected non-zero verify_exit_code")
    _assert(sb["verify"]["verified"] is False, "spend_bad_body: expected verified == false")
    sb_spend = _report_by_symbol(sb["verify"], "spend", "spend_bad_body")
    _assert(sb_spend["status"] == "refuted", "spend_bad_body: spend must be refuted")
    _assert(
        any(o.get("code") == "V0104" and o.get("status") == "refuted" for o in sb_spend["obligations"]),
        f"spend_bad_body: expected refuted V0104 obligation, got {sb_spend['obligations']}",
    )
    sb_ce = sb_spend.get("counterexample") or {}
    _assert(sb_ce.get("validated") is True, f"spend_bad_body: counterexample must be validated: {sb_ce}")
    _assert(
        (sb_ce.get("inputs") or {}).get("left") == "1"
        and (sb_ce.get("observed") or {}).get("ret") == "-1",
        f"spend_bad_body: expected counterexample left=1, ret=-1, got {sb_ce}",
    )
    _assert(sb["run"]["blocked_by_verification"] is True, "spend_bad_body: run must be blocked")
    _assert(
        sb["run"]["exit_code"] != 0 and "refusing to run unverified program" in sb["run"]["stderr"],
        f"spend_bad_body: unexpected run block output {sb['run']}",
    )

    # spend_exact_debit
    se = budget_variants["spend_exact_debit"]
    _check_verify_summary_fields(se["verify"], "spend_exact_debit")
    _assert(se["verify_exit_code"] == 0, "spend_exact_debit: expected verify_exit_code == 0")
    _assert(se["verify"]["verified"] is True, "spend_exact_debit: expected verified == true")
    se_spend = _report_by_symbol(se["verify"], "spend", "spend_exact_debit")
    _assert(se_spend["status"] == "proven" and se_spend["obligation_count"] > 0, "spend_exact_debit: spend must be proven")
    _assert(
        any("2 postcondition clause(s)" in o.get("message", "") for o in se_spend["obligations"]),
        f"spend_exact_debit: expected 2 postcondition clauses proven, got {se_spend['obligations']}",
    )
    _assert(se["run"]["blocked_by_verification"] is False, "spend_exact_debit: run should not be blocked")
    _assert(se["run"]["exit_code"] == 0 and se["run"]["stdout"] == "9\n", f"spend_exact_debit: unexpected run {se['run']}")

    # 2. Pool capacity sweep invariants
    pool_demo = demos["pool"]
    byte_model = pool_demo["byte_model"]
    _assert(byte_model["pool_slice_overhead_bytes"] == 16, "pool: overhead must be 16")
    _assert(byte_model["payload_bytes"] == 9, "pool: payload_bytes must be 9")
    _assert(byte_model["minimum_capacity_bytes"] == 25, "pool: minimum_capacity_bytes must be 25")
    _assert(pool_demo["capacities_bytes"] == list(POOL_CAPACITIES), "pool: unexpected capacities list")

    pool_variants = {v["capacity_bytes"]: v for v in pool_demo["variants"]}
    _assert(set(pool_variants.keys()) == set(POOL_CAPACITIES), "pool: missing capacities")
    for cap in POOL_CAPACITIES:
        pv = pool_variants[cap]
        label = f"pool_{cap}"
        _check_verify_summary_fields(pv["verify"], label)
        _assert(pv["verify_exit_code"] == 0 and pv["verify"]["verified"] is True, f"{label}: must verify")
        _assert(pv["run"]["blocked_by_verification"] is False, f"{label}: run should not be blocked")
        if cap < POOL_MINIMUM_CAPACITY_BYTES:
            _assert(
                pv["run"]["exit_code"] == 1 and pv["run"]["stdout"] == "PoolFull\n",
                f"{label}: expected PoolFull (exit 1), got {pv['run']}",
            )
        else:
            _assert(
                pv["run"]["exit_code"] == 0 and pv["run"]["stdout"] == f"{POOL_PAYLOAD}\n",
                f"{label}: expected {POOL_PAYLOAD!r} (exit 0), got {pv['run']}",
            )

    # 3. Scope deterministic cancellation trace invariants
    scope_demo = demos["scope"]
    _assert(scope_demo["seed"] == SCOPE_SEED, f"scope: expected seed {SCOPE_SEED}")
    _assert(len(scope_demo["variants"]) == 1, "scope: expected 1 variant")
    sc = scope_demo["variants"][0]
    _check_verify_summary_fields(sc["verify"], sc["id"])
    _assert(sc["verify_exit_code"] == 0 and sc["verify"]["verified"] is True, "scope: must verify")
    _assert(sc["test_exit_code"] == 0, f"scope: expected test_exit_code == 0, got {sc['test_exit_code']}")
    test_out = sc["test"]
    _assert(test_out.get("ok") is True and test_out.get("passed") == 1 and test_out.get("failed") == 0, f"scope: test failed {test_out}")
    _assert(test_out.get("seed") == SCOPE_SEED_HEX, f"scope: unexpected seed {test_out.get('seed')}")

    tests = test_out.get("tests") or []
    _assert(len(tests) == 1, f"scope: expected 1 sim test entry, got {len(tests)}")
    sim_test = tests[0]
    _assert(sim_test.get("name") == "scoped_cancel_and_reclaim", f"scope: unexpected test name {sim_test.get('name')}")
    _assert(sim_test.get("kind") == "sim", "scope: expected kind == 'sim'")
    _assert(sim_test.get("status") == "pass", "scope: expected status == 'pass'")
    _assert(sim_test.get("deterministic") is True, "scope: expected deterministic == true")
    _assert(sim_test.get("elapsed_virtual_ms") == 5, f"scope: expected elapsed_virtual_ms == 5, got {sim_test.get('elapsed_virtual_ms')}")

    trace = sim_test.get("trace") or []
    expected_ordered_events = [
        "0 async.begin",
        "5 async.cancel 0",
        "5 async.ack 0",
        "5 net.close 1 true",
        "5 async.reclaim",
    ]
    positions = []
    for ev in expected_ordered_events:
        _assert(ev in trace, f"scope: missing expected trace event {ev!r} in {trace}")
        positions.append(trace.index(ev))
    _assert(
        positions == sorted(positions),
        f"scope: trace events out of causal order: {list(zip(expected_ordered_events, positions))}",
    )

    sim_runtime = scope_demo["sim_runtime"]
    _assert(sim_runtime.get("deterministic") is True, "scope sim_runtime: expected deterministic == true")
    sim_trace = sim_runtime.get("trace") or {}
    _assert(sim_trace.get("seed") == SCOPE_SEED, f"scope sim_runtime: expected seed {SCOPE_SEED}")
    _assert(sim_trace.get("cancelled_requested") == 1, "scope sim_runtime: expected cancelled_requested == 1")
    _assert(sim_trace.get("cancelled_acked") == 1, "scope sim_runtime: expected cancelled_acked == 1")
    _assert(sim_trace.get("reclaim_after_ack") is True, "scope sim_runtime: expected reclaim_after_ack == true")
    _assert(sim_trace.get("leaked_handles") == 0, "scope sim_runtime: expected leaked_handles == 0")


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Generate and/or validate deterministic Trout interactive demo JSON artifacts."
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=None,
        help="Write the JSON bundle to this path (writes to stdout if omitted and --check is not set).",
    )
    parser.add_argument(
        "--trout",
        type=str,
        default=None,
        help="Path to the trout CLI binary (default: <repo>/target/debug/trout if present, else trout on PATH).",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Validate every expected verdict, counterexample, PoolFull/Ok boundary, and cancellation trace invariant.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        trout = resolve_trout(args.trout)
        bundle, tmp_dir = generate_bundle(trout)
        if args.check:
            validate_bundle(bundle, tmp_dir)
    except (FileNotFoundError, RuntimeError, AssertionError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    rendered = json.dumps(bundle, indent=2, sort_keys=True) + "\n"
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
        if args.check:
            print(
                f"demo artifacts verified and written to {args.out} "
                f"(budget: {len(bundle['demos']['budget']['variants'])}, "
                f"pool: {len(bundle['demos']['pool']['variants'])}, "
                f"scope: {len(bundle['demos']['scope']['variants'])})",
                file=sys.stderr,
            )
    elif args.check:
        print(
            f"demo artifacts check passed "
            f"(budget: {len(bundle['demos']['budget']['variants'])}, "
            f"pool: {len(bundle['demos']['pool']['variants'])}, "
            f"scope: {len(bundle['demos']['scope']['variants'])})"
        )
    else:
        sys.stdout.write(rendered)

    return 0


if __name__ == "__main__":
    sys.exit(main())
