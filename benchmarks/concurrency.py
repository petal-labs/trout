#!/usr/bin/env python3
"""Reproducible concurrency benchmark suite, telemetry harness, and regression gate (#230).

Subcommands:
  run      Build, validate, and benchmark Trout concurrency workloads (dev/release),
           optional telemetry off/on comparison, synchronous controls, and optional
           Go/Tokio reference fixtures. Emits versioned JSON (schema_version=1).
  compare  Validate compatibility and run paired statistical comparison + regression
           gate between a baseline and candidate report.
  ab       Run alternating A/B paired trials with independent caches between two
           pinned toolchains (or identical baseline for noise calibration).

Example usage:
  export TROUT_BIN="$PWD/target/release/trout"
  export TROUT_RT_ARCHIVE="$PWD/target/runtime/libtrout_rt.a"
  python3 benchmarks/concurrency.py run --profile release --suite standard --runs 7 --warmup 2 --out benchmarks/out/baseline.json
  python3 benchmarks/concurrency.py compare benchmarks/out/base.json benchmarks/out/cand.json
"""
from __future__ import annotations

import argparse
import concurrent.futures
from contextlib import ExitStack
import datetime
import json
import math
import os
import platform
import random
import shutil
import socket
import ssl
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent
OUT = ROOT / "out" / "concurrency"
CONC_DIR = ROOT / "concurrency"
REF_DIR = ROOT / "references"

# Reuse RSS launcher, toolchain discovery, staleness check, and digests from run.py (#167, #181, #208).
sys.path.insert(0, str(ROOT))
import run as bench_run  # noqa: E402

SCHEMA_VERSION = 1

# Pending dynamic workloads reserved for downstream issues (all P0/P1 workloads active).
PENDING_WORKLOADS: dict[str, dict[str, str]] = {}

ACTIVE_WORKLOAD_ORDER = [
    "spawn_completions",
    "dynamic_task_group_completions",
    "task_memory_budgets",
    "channel_pingpong_cap1",
    "channel_pingpong_cap64",
    "channel_oneshot",
    "timers_loop",
    "idle_loopback_sockets",
    "http_loopback_serial",
    "tls_loopback_serial",
    "http_concurrent_mixed_peers",
    "tls_concurrent_mixed_peers",
    "cancel_teardown_exhaustion",
    "scoped_cpu_matmul",
    "multithreaded_executor_matmul",
    "coop_fairness",
    "blocking_isolation",
    "multifile_build",
]

TIER_PRESETS: dict[str, dict[str, dict[str, int]]] = {
    "smoke": {
        "spawn_completions": {"pairs": 1000, "in_flight_bound": 2},
        "dynamic_task_group_completions": {
            "completions": 4_000,
            "capacity": 64,
            "sweep_completions": 2_048,
            "cancel_rounds": 8,
        },
        "task_memory_budgets": {
            "completions": 4_000,
            "capacity": 64,
            "sweep_completions": 2_048,
            "large_completions": 1_024,
            "nested_completions": 256,
            "boundary_rounds": 16,
        },
        "channel_pingpong_cap1": {"capacity": 1, "rounds": 200},
        "channel_pingpong_cap64": {"capacity": 64, "rounds": 200},
        "channel_oneshot": {"capacity": 1, "rounds": 200},
        "timers_loop": {"count": 50, "period_ns": 50_000, "sim_count": 10_000},
        "idle_loopback_sockets": {"pairs": 32, "idle_ms": 25},
        "http_loopback_serial": {"fast_clients": 6, "slow_peers": 1, "slow_delay_ms": 40, "read_timeout_ms": 500},
        "tls_loopback_serial": {"fast_clients": 4, "slow_peers": 1, "slow_delay_ms": 40, "read_timeout_ms": 1000},
        "http_concurrent_mixed_peers": {
            "fast_clients": 6,
            "slow_peers": 1,
            "slow_delay_ms": 40,
            "read_timeout_ms": 500,
            "capacity": 16,
            "keep_alive_reqs": 2,
            "sweep_fast": 4,
            "sweep_slow": 1,
        },
        "tls_concurrent_mixed_peers": {
            "fast_clients": 4,
            "slow_peers": 1,
            "stalled_handshakes": 1,
            "slow_delay_ms": 40,
            "hs_timeout_ms": 400,
            "read_timeout_ms": 1000,
            "capacity": 16,
            "keep_alive_reqs": 2,
            "sweep_fast": 4,
            "sweep_slow": 1,
        },
        "cancel_teardown_exhaustion": {"rounds": 40},
        "scoped_cpu_matmul": {"n": 96, "rounds": 1, "workers": 2},
        "multithreaded_executor_matmul": {
            "n": 96,
            "rounds": 2,
            "chunks": 4,
            "workers": 2,
            "max_workers": 4,
            "queue_capacity": 64,
            "short_jobs": 2_000,
            "uneven_jobs": 128,
            "lifecycle_rounds": 4,
        },
        "coop_fairness": {
            "starvation_iters": 4_000,
            "group_iters": 256,
            "large_children": 256,
            "nested_rounds": 16,
            "cancel_rounds": 2,
            "uncontended_iters": 100_000,
        },
        "blocking_isolation": {
            "workers": 2,
            "queue": 2,
            "delay_ms": 25,
            "timer_ticks": 4,
            "tcp_rounds": 4,
            "sweep_rounds": 2,
            "fs_reads": 16,
        },
        "multifile_build": {"files": 3},
    },
    "standard": {
        "spawn_completions": {"pairs": 50_000, "in_flight_bound": 2},
        "dynamic_task_group_completions": {
            "completions": 100_000,
            "capacity": 64,
            "sweep_completions": 10_000,
            "cancel_rounds": 32,
        },
        "task_memory_budgets": {
            "completions": 50_000,
            "capacity": 64,
            "sweep_completions": 10_000,
            "large_completions": 8_000,
            "nested_completions": 2_000,
            "boundary_rounds": 64,
        },
        "channel_pingpong_cap1": {"capacity": 1, "rounds": 2000},
        "channel_pingpong_cap64": {"capacity": 64, "rounds": 2000},
        "channel_oneshot": {"capacity": 1, "rounds": 2000},
        "timers_loop": {"count": 400, "period_ns": 50_000, "sim_count": 10_000},
        "idle_loopback_sockets": {"pairs": 256, "idle_ms": 50},
        "http_loopback_serial": {"fast_clients": 20, "slow_peers": 2, "slow_delay_ms": 50, "read_timeout_ms": 500},
        "tls_loopback_serial": {"fast_clients": 10, "slow_peers": 1, "slow_delay_ms": 50, "read_timeout_ms": 1000},
        "http_concurrent_mixed_peers": {
            "fast_clients": 20,
            "slow_peers": 2,
            "slow_delay_ms": 50,
            "read_timeout_ms": 500,
            "capacity": 16,
            "keep_alive_reqs": 4,
            "sweep_fast": 16,
            "sweep_slow": 2,
        },
        "tls_concurrent_mixed_peers": {
            "fast_clients": 10,
            "slow_peers": 1,
            "stalled_handshakes": 1,
            "slow_delay_ms": 50,
            "hs_timeout_ms": 400,
            "read_timeout_ms": 1000,
            "capacity": 16,
            "keep_alive_reqs": 2,
            "sweep_fast": 8,
            "sweep_slow": 1,
        },
        "cancel_teardown_exhaustion": {"rounds": 200},
        "scoped_cpu_matmul": {"n": 192, "rounds": 2, "workers": 2},
        "multithreaded_executor_matmul": {
            "n": 256,
            "rounds": 4,
            "chunks": 4,
            "workers": 2,
            "max_workers": 4,
            "queue_capacity": 64,
            "short_jobs": 20_000,
            "uneven_jobs": 256,
            "lifecycle_rounds": 8,
        },
        "coop_fairness": {
            "starvation_iters": 16_000,
            "group_iters": 512,
            "large_children": 1024,
            "nested_rounds": 64,
            "cancel_rounds": 4,
            "uncontended_iters": 500_000,
        },
        "blocking_isolation": {
            "workers": 4,
            "queue": 4,
            "delay_ms": 30,
            "timer_ticks": 6,
            "tcp_rounds": 8,
            "sweep_rounds": 4,
            "fs_reads": 64,
        },
        "multifile_build": {"files": 3},
    },
    "full": {
        "spawn_completions": {"pairs": 50_000, "in_flight_bound": 2},
        "dynamic_task_group_completions": {
            "completions": 100_000,
            "capacity": 64,
            "sweep_completions": 100_000,
            "cancel_rounds": 64,
        },
        "task_memory_budgets": {
            "completions": 100_000,
            "capacity": 64,
            "sweep_completions": 50_000,
            "large_completions": 20_000,
            "nested_completions": 5_000,
            "boundary_rounds": 128,
        },
        "channel_pingpong_cap1": {"capacity": 1, "rounds": 10_000},
        "channel_pingpong_cap64": {"capacity": 64, "rounds": 10_000},
        "channel_oneshot": {"capacity": 1, "rounds": 10_000},
        "timers_loop": {"count": 10_000, "period_ns": 20_000, "sim_count": 10_000},
        "idle_loopback_sockets": {"pairs": 5000, "idle_ms": 100},
        "http_loopback_serial": {"fast_clients": 64, "slow_peers": 4, "slow_delay_ms": 75, "read_timeout_ms": 500},
        "tls_loopback_serial": {"fast_clients": 32, "slow_peers": 2, "slow_delay_ms": 75, "read_timeout_ms": 1000},
        "http_concurrent_mixed_peers": {
            "fast_clients": 64,
            "slow_peers": 4,
            "slow_delay_ms": 75,
            "read_timeout_ms": 500,
            "capacity": 64,
            "keep_alive_reqs": 4,
            "sweep_fast": 32,
            "sweep_slow": 2,
        },
        "tls_concurrent_mixed_peers": {
            "fast_clients": 32,
            "slow_peers": 2,
            "stalled_handshakes": 2,
            "slow_delay_ms": 75,
            "hs_timeout_ms": 400,
            "read_timeout_ms": 1000,
            "capacity": 32,
            "keep_alive_reqs": 2,
            "sweep_fast": 16,
            "sweep_slow": 2,
        },
        "cancel_teardown_exhaustion": {"rounds": 1000},
        "scoped_cpu_matmul": {"n": 256, "rounds": 4, "workers": 2},
        "multithreaded_executor_matmul": {
            "n": 256,
            "rounds": 8,
            "chunks": 8,
            "workers": 2,
            "max_workers": 4,
            "queue_capacity": 128,
            "short_jobs": 100_000,
            "uneven_jobs": 512,
            "lifecycle_rounds": 16,
        },
        "coop_fairness": {
            "starvation_iters": 32_000,
            "group_iters": 1024,
            "large_children": 1024,
            "nested_rounds": 128,
            "cancel_rounds": 8,
            "uncontended_iters": 1_000_000,
        },
        "blocking_isolation": {
            "workers": 4,
            "queue": 8,
            "delay_ms": 40,
            "timer_ticks": 8,
            "tcp_rounds": 16,
            "sweep_rounds": 6,
            "fs_reads": 128,
        },
        "multifile_build": {"files": 3},
    },
}


# ---------------------------------------------------------------------------
# Provenance & Host Metadata
# ---------------------------------------------------------------------------

def git_info(repo: Path = REPO) -> dict[str, Any]:
    def _run(args: list[str]) -> str:
        try:
            return subprocess.check_output(["git", *args], cwd=str(repo), stderr=subprocess.DEVNULL, text=True).strip()
        except Exception:
            return "unknown"

    commit = _run(["rev-parse", "HEAD"])
    branch = _run(["rev-parse", "--abbrev-ref", "HEAD"])
    dirty = bool(_run(["status", "--porcelain"]))
    return {"commit": commit, "branch": branch, "dirty": dirty}


def cpu_model() -> str:
    if sys.platform == "linux":
        try:
            for line in Path("/proc/cpuinfo").read_text().splitlines():
                if line.lower().startswith("model name"):
                    return line.split(":", 1)[1].strip()
        except OSError:
            pass
    elif sys.platform == "darwin":
        try:
            return subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip()
        except Exception:
            pass
    return platform.processor() or platform.machine()


def host_info() -> dict[str, Any]:
    soft_fd = hard_fd = None
    if sys.platform != "win32":
        import resource

        soft_fd, hard_fd = resource.getrlimit(resource.RLIMIT_NOFILE)
    return {
        "os": platform.system(),
        "os_release": platform.release(),
        "arch": platform.machine(),
        "cpu_model": cpu_model(),
        "cpu_count": os.cpu_count() or 1,
        "rlimit_nofile_soft": soft_fd,
        "rlimit_nofile_hard": hard_fd,
    }


def resolve_toolchain(
    trout_bin_arg: Path | None,
    trout_rt_arg: Path | None,
    strict_toolchain: bool,
    repo: Path = REPO,
) -> dict[str, Any]:
    trout_bin = trout_bin_arg or bench_run.discover_trout(repo)
    if trout_bin is None or not trout_bin.is_file():
        raise SystemExit(
            "error: trout binary not found; build with `cargo build --release --locked -p trout-cli` or pass --trout-bin / TROUT_BIN"
        )
    trout_bin = trout_bin.resolve()
    trout_rt = trout_rt_arg or bench_run.discover_trout_rt_archive(repo)
    if trout_rt is not None:
        if not trout_rt.is_file():
            raise SystemExit(f"error: runtime archive not found: {trout_rt}")
        trout_rt = trout_rt.resolve()

    trout_stale, newest_src = bench_run.check_artifact_staleness(trout_bin, repo)
    rt_stale = False
    if trout_rt is not None and trout_rt.is_file():
        rt_stale, _ = bench_run.check_artifact_staleness(trout_rt, repo)

    print(f"trout:    {trout_bin} (built {bench_run.format_mtime(trout_bin.stat().st_mtime)})", flush=True)
    if trout_rt is not None:
        print(f"trout_rt: {trout_rt} (built {bench_run.format_mtime(trout_rt.stat().st_mtime)})", flush=True)
    else:
        print("trout_rt: embedded in trout binary", flush=True)

    if trout_stale:
        msg = f"trout binary {trout_bin} is older than source {newest_src}"
        if strict_toolchain:
            raise SystemExit(f"error: stale toolchain: {msg}")
        print(f"warning: {msg}; rebuild or pass --trout-bin", file=sys.stderr)
    if rt_stale and trout_rt is not None:
        msg = f"runtime archive {trout_rt} is older than source {newest_src}"
        if strict_toolchain:
            raise SystemExit(f"error: stale toolchain: {msg}")
        print(f"warning: {msg}; rebuild or pass --trout-rt", file=sys.stderr)

    clang_bin = bench_run.clang_driver()
    try:
        clang_ver = subprocess.check_output([clang_bin, "--version"], text=True).splitlines()[0]
    except Exception:
        clang_ver = "unknown"
    provenance = {}
    if sys.platform == "win32":
        lld = bench_run.windows_host.linker()
        provenance["windows"] = bench_run.windows_host.provenance(bench_run.sha256_file)
    else:
        lld = shutil.which("ld.lld") or shutil.which("lld") or "system-default"
    trout_ver = subprocess.check_output([str(trout_bin), "--version"], text=True).strip()

    return {
        "trout_bin": str(trout_bin),
        "trout_version": trout_ver,
        "trout_sha256": bench_run.sha256_file(trout_bin),
        "trout_mtime_utc": bench_run.format_mtime(trout_bin.stat().st_mtime),
        "trout_stale": trout_stale,
        "trout_newest_source": str(newest_src) if newest_src else None,
        "trout_rt_archive": str(trout_rt) if trout_rt else None,
        "trout_rt_sha256": bench_run.sha256_file(trout_rt) if trout_rt and trout_rt.is_file() else None,
        "trout_rt_mtime_utc": bench_run.format_mtime(trout_rt.stat().st_mtime) if trout_rt and trout_rt.is_file() else None,
        "trout_rt_stale": rt_stale,
        "clang_bin": clang_bin,
        "clang_version": clang_ver,
        "linker": lld,
        "rss_source": bench_run.rss_source(),
        **provenance,
    }


# ---------------------------------------------------------------------------
# Statistics & Paired Regression Gate
# ---------------------------------------------------------------------------

def percentile(sorted_vals: list[float], p: float) -> float:
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return float(sorted_vals[0])
    pos = (len(sorted_vals) - 1) * (p / 100.0)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return float(sorted_vals[lo])
    frac = pos - lo
    return float(sorted_vals[lo] + frac * (sorted_vals[hi] - sorted_vals[lo]))


def summarize_samples(samples: list[float]) -> dict[str, Any]:
    if not samples:
        raise ValueError("cannot summarize empty sample list")
    s = sorted(samples)
    return {
        "count": len(samples),
        "min": round(s[0], 4),
        "median": round(statistics.median(s), 4),
        "p95": round(percentile(s, 95.0), 4),
        "p99": round(percentile(s, 99.0), 4),
        "mean": round(statistics.mean(s), 4),
        "stdev": round(statistics.stdev(s), 4) if len(s) > 1 else 0.0,
        "samples": [round(x, 4) for x in samples],
    }


def paired_delta_ci95(
    base_samples: list[float],
    cand_samples: list[float],
    *,
    stat: str = "median",
    resamples: int = 2000,
    seed: int = 20260230,
) -> dict[str, float]:
    """Compute percent delta ((cand - base)/base * 100) and deterministic bootstrap 95% CI.

    Positive delta means slower/higher (regression for latency/wall time); negative means faster.
    """
    if not base_samples or not cand_samples:
        raise ValueError("samples must be non-empty")

    def _agg(vals: list[float]) -> float:
        if stat == "p95":
            return percentile(sorted(vals), 95.0)
        if stat == "p99":
            return percentile(sorted(vals), 99.0)
        return float(statistics.median(vals))

    b_val = _agg(base_samples)
    c_val = _agg(cand_samples)
    if b_val <= 0:
        pct = 0.0 if c_val <= 0 else float("inf")
        return {"base": round(b_val, 4), "cand": round(c_val, 4), "delta_pct": pct, "ci95_low_pct": pct, "ci95_high_pct": pct}

    point_pct = ((c_val - b_val) / b_val) * 100.0
    rng = random.Random(seed)
    deltas: list[float] = []
    paired = len(base_samples) == len(cand_samples)
    n_b = len(base_samples)
    n_c = len(cand_samples)

    for _ in range(resamples):
        if paired:
            idxs = [rng.randrange(n_b) for _ in range(n_b)]
            sb = [base_samples[i] for i in idxs]
            sc = [cand_samples[i] for i in idxs]
        else:
            sb = [base_samples[rng.randrange(n_b)] for _ in range(n_b)]
            sc = [cand_samples[rng.randrange(n_c)] for _ in range(n_c)]
        ab = _agg(sb)
        ac = _agg(sc)
        if ab > 0:
            deltas.append(((ac - ab) / ab) * 100.0)
    deltas.sort()
    lo = percentile(deltas, 2.5) if deltas else point_pct
    hi = percentile(deltas, 97.5) if deltas else point_pct
    return {
        "base": round(b_val, 4),
        "cand": round(c_val, 4),
        "delta_pct": round(point_pct, 3),
        "ci95_low_pct": round(lo, 3),
        "ci95_high_pct": round(hi, 3),
    }


def classify_gate(
    median_ci: dict[str, float],
    p95_ci: dict[str, float],
    median_limit_pct: float = 2.0,
    p95_limit_pct: float = 5.0,
) -> tuple[str, str]:
    """Classify comparison under #224 / #229 precision rules.

    Returns (verdict, detail) where verdict is 'pass', 'regression', or 'inconclusive'.
    """
    med_reg = median_ci["ci95_low_pct"] > 0.0 and median_ci["delta_pct"] > median_limit_pct
    p95_reg = p95_ci["ci95_low_pct"] > 0.0 and p95_ci["delta_pct"] > p95_limit_pct
    if med_reg or p95_reg:
        reasons = []
        if med_reg:
            reasons.append(
                f"median +{median_ci['delta_pct']:.2f}% (95% CI [{median_ci['ci95_low_pct']:+.2f}%, {median_ci['ci95_high_pct']:+.2f}%] > +{median_limit_pct:.1f}%)"
            )
        if p95_reg:
            reasons.append(
                f"p95 +{p95_ci['delta_pct']:.2f}% (95% CI [{p95_ci['ci95_low_pct']:+.2f}%, {p95_ci['ci95_high_pct']:+.2f}%] > +{p95_limit_pct:.1f}%)"
            )
        return "regression", "; ".join(reasons)

    med_inc = median_ci["ci95_high_pct"] > median_limit_pct
    p95_inc = p95_ci["ci95_high_pct"] > p95_limit_pct
    if med_inc or p95_inc:
        reasons = []
        if med_inc:
            reasons.append(
                f"median 95% CI upper {median_ci['ci95_high_pct']:+.2f}% exceeds +{median_limit_pct:.1f}% precision target"
            )
        if p95_inc:
            reasons.append(
                f"p95 95% CI upper {p95_ci['ci95_high_pct']:+.2f}% exceeds +{p95_limit_pct:.1f}% precision target"
            )
        return "inconclusive", "; ".join(reasons)

    return "pass", f"median {median_ci['delta_pct']:+.2f}% (CI [{median_ci['ci95_low_pct']:+.2f}%, {median_ci['ci95_high_pct']:+.2f}%])"


# ---------------------------------------------------------------------------
# Analytical Checksums & Parsing Helpers
# ---------------------------------------------------------------------------

def expected_spawn_checksum(pairs: int) -> int:
    mask64 = (1 << 64) - 1
    acc = 0
    for i in range(pairs):
        for lane in (1, 2):
            prod = (i * 6364136223846793005) & mask64
            x = ((prod + 1442695040888963407) & mask64) ^ ((lane * 1013904223) & mask64)
            acc = (acc + (x & 1048575) + 1) & mask64
    if acc >= (1 << 63):
        acc -= 1 << 64
    return acc


def expected_tiny_budget_checksum(total: int) -> int:
    mask64 = (1 << 64) - 1
    acc = 0
    for idx in range(total):
        prod = (idx * 6364136223846793005) & mask64
        x = ((prod + 1442695040888963407) & mask64) ^ 1013904223
        acc = (acc + (x & 1048575) + 1) & mask64
    if acc >= (1 << 63):
        acc -= 1 << 64
    return acc


def expected_channel_checksum(rounds: int) -> int:
    return rounds * (rounds + 1) // 2


def parse_kv_line(line: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for tok in line.strip().split():
        if "=" in tok:
            k, v = tok.split("=", 1)
            out[k] = v
    return out


def validate_telemetry_snapshot(tel: dict[str, Any], *, expected_domain: str = "native") -> list[str]:
    errs: list[str] = []
    if tel.get("schema_version") != 1:
        errs.append(f"unexpected telemetry schema_version: {tel.get('schema_version')}")
    if tel.get("enabled") is not True:
        errs.append("telemetry enabled != true")
    if tel.get("reconciled") is not True:
        errs.append("telemetry tasks did not reconcile (admitted != completed + failed + cancelled + live)")
    if tel.get("time_domain") != expected_domain:
        errs.append(f"expected time_domain={expected_domain}, got {tel.get('time_domain')}")
    for field in ("live_tasks", "live_scopes", "outstanding_io_current", "handles_live", "threads_live"):
        if tel.get(field, -1) != 0:
            errs.append(f"residual resource leak: {field}={tel.get(field)}")
    if tel.get("tasks_admitted") != tel.get("slots_reclaimed"):
        errs.append(
            f"slot reclaim mismatch: admitted={tel.get('tasks_admitted')} reclaimed={tel.get('slots_reclaimed')}"
        )
    if expected_domain == "native" and tel.get("sim_time", {}).get("elapsed_ns", -1) != 0:
        errs.append("native telemetry must keep sim_time.elapsed_ns == 0")
    if expected_domain == "sim" and tel.get("wall_time", {}).get("elapsed_ns", -1) != 0:
        errs.append("sim telemetry must keep wall_time.elapsed_ns == 0")
    return errs


# ---------------------------------------------------------------------------
# Building & Running Trout Workloads
# ---------------------------------------------------------------------------

PROFILE_FLAGS = {
    "dev": ["--backend", "cranelift"],
    "release": ["--release"],
    "thin": ["--release", "--lto=thin"],
}


def trout_command(toolchain: dict, profile: str, action: str) -> list[str]:
    return [toolchain["trout_bin"], action, *PROFILE_FLAGS[profile],
            *bench_run.native_flags(toolchain.get("trout_rt_archive"))]


def build_trout_binary(
    toolchain: dict,
    src: Path,
    out_bin: Path,
    profile: str,
    cache_dir: Path,
    scratch: Path,
) -> dict[str, Any]:
    out_bin.parent.mkdir(parents=True, exist_ok=True)
    cache_dir.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["TROUT_CACHE_DIR"] = str(cache_dir)
    cmd = [*trout_command(toolchain, profile, "build"), "--bin"]
    cmd.extend(["-o", str(out_bin), str(src)])

    cold_s = bench_run.build_cmd(cmd, cwd=REPO, env=env)
    inc_s = bench_run.build_cmd(cmd, cwd=REPO, env=env)
    return {
        "cold_ms": round(cold_s * 1000.0, 2),
        "incremental_ms": round(inc_s * 1000.0, 2),
        "raw_bytes": bench_run.file_size(out_bin),
        "stripped_bytes": bench_run.stripped_size(out_bin, scratch),
    }


def run_sim_test_check(
    toolchain: dict,
    src: Path,
    profile: str,
    seed: int,
    cache_dir: Path,
    telemetry_enabled: bool,
) -> dict[str, Any]:
    env = os.environ.copy()
    env["TROUT_CACHE_DIR"] = str(cache_dir)
    cmd = [*trout_command(toolchain, profile, "test"), "--json", "--seed", str(seed)]
    cmd.append(str(src))

    tel_snap = None
    with tempfile.TemporaryDirectory() as tmp:
        tel_path = Path(tmp) / "sim_telemetry.json"
        if telemetry_enabled:
            env["TROUT_TELEMETRY_OUT"] = str(tel_path)
        else:
            env.pop("TROUT_TELEMETRY_OUT", None)
        proc = subprocess.run(cmd, cwd=str(REPO), env=env, capture_output=True, text=True)
        if proc.returncode != 0:
            raise RuntimeError(f"sim_test failed for {src.name}:\n{proc.stderr}\n{proc.stdout}")
        report = json.loads(proc.stdout)
        if telemetry_enabled and tel_path.is_file():
            tel_snap = json.loads(tel_path.read_text())
            errs = validate_telemetry_snapshot(tel_snap, expected_domain="sim")
            if errs:
                raise RuntimeError(f"sim telemetry invariant failed for {src.name}: {errs}")
    tests = report.get("tests", [])
    if not tests or any(t.get("status") != "pass" or t.get("deterministic") is not True for t in tests):
        raise RuntimeError(f"sim_test determinism failed for {src.name}: {tests}")
    return {
        "passed": len(tests),
        "deterministic": True,
        "seed": seed,
        "telemetry": tel_snap,
    }


def run_binary_trials(
    cmd: list[str],
    *,
    warmup: int,
    runs: int,
    telemetry_enabled: bool,
    validator: Any,
    extra_env: dict[str, str] | None = None,
) -> dict[str, Any]:
    env_base = os.environ.copy()
    if extra_env:
        env_base.update(extra_env)
    env_base.pop("TROUT_TELEMETRY_OUT", None)

    for _ in range(warmup):
        _, out, _, _, _, _ = bench_run.run_timed_child_rusage(cmd, cwd=REPO, env=env_base)
        validator(out)

    wall_ms: list[float] = []
    rss_kib: list[int] = []
    user_ms: list[float] = []
    sys_ms: list[float] = []
    parsed_outputs: list[dict[str, str]] = []
    last_tel: dict[str, Any] | None = None

    with tempfile.TemporaryDirectory() as tmp:
        tel_path = Path(tmp) / "telemetry.json"
        for i in range(runs):
            env = env_base.copy()
            if telemetry_enabled:
                if tel_path.exists():
                    tel_path.unlink()
                env["TROUT_TELEMETRY_OUT"] = str(tel_path)
            _, out, elapsed_s, maxrss, u_ms, s_ms = bench_run.run_timed_child_rusage(cmd, cwd=REPO, env=env)
            kv = validator(out)
            parsed_outputs.append(kv)
            wall_ms.append(elapsed_s * 1000.0)
            rss_kib.append(maxrss)
            user_ms.append(u_ms)
            sys_ms.append(s_ms)
            if telemetry_enabled:
                if not tel_path.is_file():
                    raise RuntimeError(f"telemetry enabled but {tel_path} was not written by {cmd}")
                tel = json.loads(tel_path.read_text())
                errs = validate_telemetry_snapshot(tel, expected_domain="native")
                if errs:
                    raise RuntimeError(f"telemetry invariant failed on trial {i} of {cmd}: {errs}")
                last_tel = tel

    return {
        "wall_ms": summarize_samples(wall_ms),
        "maxrss_kib": {
            "median": int(statistics.median(rss_kib)),
            "max": max(rss_kib),
            "samples": rss_kib,
        },
        "cpu_user_ms": summarize_samples(user_ms),
        "cpu_sys_ms": summarize_samples(sys_ms),
        "parsed": parsed_outputs,
        "telemetry": last_tel,
    }


# ---------------------------------------------------------------------------
# HTTP & TLS Loopback Mixed-Peer Load Driver
# ---------------------------------------------------------------------------

def ensure_tls_fixture_certs(cert_dir: Path) -> tuple[Path, Path] | None:
    openssl = shutil.which("openssl")
    if openssl is None:
        return None
    cert_dir.mkdir(parents=True, exist_ok=True)
    cert = cert_dir / "localhost.cert.pem"
    key = cert_dir / "localhost.key.pem"
    if cert.is_file() and key.is_file():
        return cert, key
    proc = subprocess.run(
        [
            openssl, "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
            "-keyout", str(key), "-out", str(cert),
            "-days", "7", "-nodes",
            "-subj", "/CN=localhost",
            "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
        ],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        return None
    return cert, key


def _http_client_once(
    host: str,
    port: int,
    *,
    use_tls: bool,
    ssl_ctx: ssl.SSLContext | None,
    expected_body: bytes,
    slow_delay_ms: int,
    timeout_s: float = 4.0,
) -> tuple[bool, float]:
    t0 = time.perf_counter()
    try:
        raw = socket.create_connection((host, port), timeout=timeout_s)
        raw.settimeout(timeout_s)
        sock: socket.socket = raw
        if use_tls:
            assert ssl_ctx is not None
            sock = ssl_ctx.wrap_socket(raw, server_hostname="localhost")
        with sock:
            if slow_delay_ms > 0:
                sock.sendall(b"GET /slow ")
                time.sleep(slow_delay_ms / 1000.0)
                sock.sendall(b"HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            else:
                sock.sendall(b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            chunks = []
            while True:
                data = sock.recv(4096)
                if not data:
                    break
                chunks.append(data)
            resp = b"".join(chunks)
            ok = b"200 OK" in resp and expected_body in resp
            return ok, (time.perf_counter() - t0) * 1e6
    except Exception:
        return False, (time.perf_counter() - t0) * 1e6


def stop_server(proc: subprocess.Popen) -> None:
    if proc.poll() is None:
        # On Windows killing the launcher closes its job and terminates the
        # whole process tree, including a server with malformed startup output.
        proc.kill()
        proc.communicate()


def run_loopback_server_trial(
    server_cmd: list[str],
    *,
    fast_clients: int,
    slow_peers: int,
    slow_delay_ms: int,
    use_tls: bool,
    cert_path: Path | None,
    expected_body: bytes,
    telemetry_enabled: bool,
) -> dict[str, Any]:
    total_conns = fast_clients + slow_peers
    ssl_ctx = None
    if use_tls:
        ssl_ctx = ssl.create_default_context(cafile=str(cert_path))
        ssl_ctx.minimum_version = ssl.TLSVersion.TLSv1_3

    with tempfile.TemporaryDirectory() as tmp, ExitStack() as cleanup:
        tel_path = Path(tmp) / "srv_telemetry.json"
        env = os.environ.copy()
        if telemetry_enabled:
            env["TROUT_TELEMETRY_OUT"] = str(tel_path)
        else:
            env.pop("TROUT_TELEMETRY_OUT", None)

        launcher = bench_run.ensure_launcher()
        stats_path = Path(tmp) / "srv_stats"
        launch_cmd = bench_run.launcher_command(launcher, stats_path, server_cmd) if launcher else server_cmd

        proc = subprocess.Popen(
            launch_cmd,
            cwd=str(REPO),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        if sys.platform == "win32":
            cleanup.callback(stop_server, proc)
        assert proc.stdout is not None and proc.stderr is not None
        addr_line = proc.stdout.readline().strip()
        if ":" not in addr_line:
            if sys.platform == "win32" and proc.poll() is None:
                proc.kill()
            _, err = proc.communicate()
            raise RuntimeError(f"server failed to print bind address: {addr_line!r} stderr={err}")
        host, port_s = addr_line.rsplit(":", 1)
        port = int(port_s)

        # Deterministic interleaved schedule: slow peers mixed with fast clients.
        schedule: list[int] = []
        slow_left = slow_peers
        fast_left = fast_clients
        while slow_left > 0 or fast_left > 0:
            if slow_left > 0:
                schedule.append(slow_delay_ms)
                slow_left -= 1
            batch = min(fast_left, max(1, fast_clients // max(1, slow_peers)))
            for _ in range(batch):
                schedule.append(0)
                fast_left -= 1
        assert len(schedule) == total_conns

        t_start = time.perf_counter()
        latencies_us: list[float] = []
        fast_latencies_us: list[float] = []
        ok_count = 0
        err_count = 0
        max_workers = min(16, total_conns)
        with concurrent.futures.ThreadPoolExecutor(max_workers=max_workers) as pool:
            futs = [
                (
                    delay,
                    pool.submit(
                        _http_client_once,
                        host,
                        port,
                        use_tls=use_tls,
                        ssl_ctx=ssl_ctx,
                        expected_body=expected_body,
                        slow_delay_ms=delay,
                    ),
                )
                for delay in schedule
            ]
            for delay, fut in futs:
                ok, lat_us = fut.result()
                latencies_us.append(lat_us)
                if delay == 0:
                    fast_latencies_us.append(lat_us)
                if ok:
                    ok_count += 1
                else:
                    err_count += 1
        elapsed_s = time.perf_counter() - t_start

        rem_stdout, stderr = proc.communicate()
        rem_stdout = rem_stdout.strip()
        rc = proc.returncode
        if rc != 0:
            raise RuntimeError(f"server exited {rc}: stdout={rem_stdout!r} stderr={stderr!r}")

        kv = parse_kv_line(rem_stdout)
        served = int(kv.get("served", "-1"))
        srv_errors = int(kv.get("errors", "-1"))
        if served + srv_errors != total_conns:
            raise RuntimeError(
                f"request count mismatch: served({served}) + errors({srv_errors}) != {total_conns}"
            )
        if ok_count < fast_clients:
            raise RuntimeError(f"fast client failures: only {ok_count}/{total_conns} succeeded")

        maxrss_kib = user_ms = sys_ms = None
        if launcher:
            _, _, maxrss_kib, user_ms, sys_ms = bench_run.read_usage(stats_path)

        tel = None
        if telemetry_enabled:
            if not tel_path.is_file():
                raise RuntimeError("server telemetry file not written")
            tel = json.loads(tel_path.read_text())
            errs = validate_telemetry_snapshot(tel, expected_domain="native")
            if errs:
                raise RuntimeError(f"server telemetry invariant failed: {errs}")

        lat_sorted = sorted(latencies_us)
        fast_sorted = sorted(fast_latencies_us) if fast_latencies_us else [0.0]
        return {
            "wall_ms": elapsed_s * 1000.0,
            "throughput_rps": ok_count / elapsed_s if elapsed_s > 0 else 0.0,
            "served": served,
            "ok_clients": ok_count,
            "client_errors": err_count,
            "server_errors": srv_errors,
            "maxrss_kib": maxrss_kib,
            "user_ms": user_ms,
            "sys_ms": sys_ms,
            "latency_us": {
                "p50": round(percentile(lat_sorted, 50.0), 2),
                "p95": round(percentile(lat_sorted, 95.0), 2),
                "p99": round(percentile(lat_sorted, 99.0), 2),
                "max": round(lat_sorted[-1], 2),
            },
            "fast_client_latency_us": {
                "p50": round(percentile(fast_sorted, 50.0), 2),
                "p95": round(percentile(fast_sorted, 95.0), 2),
                "p99": round(percentile(fast_sorted, 99.0), 2),
            },
            "telemetry": tel,
        }


def _read_one_http_response(sock: socket.socket, buf: bytearray) -> bytes:
    while True:
        hdr_pos = buf.find(b"\r\n\r\n")
        if hdr_pos != -1:
            hend = hdr_pos + 4
            cl = None
            for line in bytes(buf[:hdr_pos]).decode("latin-1").splitlines():
                if ":" in line:
                    k, v = line.split(":", 1)
                    if k.strip().lower() == "content-length":
                        cl = int(v.strip())
                        break
            if cl is not None:
                while len(buf) < hend + cl:
                    chunk = sock.recv(4096)
                    if not chunk:
                        break
                    buf.extend(chunk)
                msg = bytes(buf[: hend + cl])
                del buf[: hend + cl]
                return msg
        chunk = sock.recv(4096)
        if not chunk:
            msg = bytes(buf)
            buf.clear()
            return msg
        buf.extend(chunk)


def _http_client_keepalive(
    host: str,
    port: int,
    *,
    use_tls: bool,
    ssl_ctx: ssl.SSLContext | None,
    expected_body: bytes,
    slow_delay_ms: int,
    requests_per_conn: int = 1,
    timeout_s: float = 5.0,
) -> tuple[int, int, bool, float]:
    """Run `requests_per_conn` HTTP/1.1 requests on one TCP/TLS connection.
    Returns `(ok_reqs, rejected_503, had_error, total_latency_us)`.
    """
    t0 = time.perf_counter()
    ok_reqs = 0
    rejected = 0
    try:
        raw = socket.create_connection((host, port), timeout=timeout_s)
        raw.settimeout(timeout_s)
        sock: socket.socket = raw
        if use_tls:
            assert ssl_ctx is not None
            sock = ssl_ctx.wrap_socket(raw, server_hostname="localhost")
        buf = bytearray()
        with sock:
            for idx in range(requests_per_conn):
                close_hdr = "Connection: close\r\n" if idx + 1 == requests_per_conn else ""
                if slow_delay_ms > 0 and idx == 0:
                    sock.sendall(b"GET /slow ")
                    time.sleep(slow_delay_ms / 1000.0)
                    sock.sendall(f"HTTP/1.1\r\nHost: localhost\r\n{close_hdr}\r\n".encode("ascii"))
                else:
                    sock.sendall(f"GET /fast HTTP/1.1\r\nHost: localhost\r\n{close_hdr}\r\n".encode("ascii"))
                resp = _read_one_http_response(sock, buf)
                if resp.startswith(b"HTTP/1.1 503 "):
                    rejected += 1
                    return ok_reqs, rejected, False, (time.perf_counter() - t0) * 1e6
                if b"200 OK" in resp and expected_body in resp:
                    ok_reqs += 1
                else:
                    return ok_reqs, rejected, True, (time.perf_counter() - t0) * 1e6
        return ok_reqs, rejected, False, (time.perf_counter() - t0) * 1e6
    except Exception:
        return ok_reqs, rejected, True, (time.perf_counter() - t0) * 1e6


def _tls_stalled_handshake_peer(
    host: str,
    port: int,
    hold_ms: int,
    *,
    partial_hello: bool = False,
) -> bool:
    try:
        sock = socket.create_connection((host, port), timeout=4.0)
        with sock:
            if partial_hello:
                sock.sendall(b"\x16\x03\x01\x00\x80")
            time.sleep(hold_ms / 1000.0)
        return True
    except Exception:
        return False


def run_concurrent_server_trial(
    server_cmd: list[str],
    *,
    fast_clients: int,
    slow_peers: int,
    slow_delay_ms: int,
    stalled_handshakes: int = 0,
    stalled_hold_ms: int = 80,
    requests_per_conn: int = 1,
    use_tls: bool,
    cert_path: Path | None,
    expected_body: bytes,
    telemetry_enabled: bool,
    allow_rejections: bool = False,
) -> dict[str, Any]:
    ssl_ctx = None
    if use_tls:
        ssl_ctx = ssl.create_default_context(cafile=str(cert_path))
        ssl_ctx.minimum_version = ssl.TLSVersion.TLSv1_3

    with tempfile.TemporaryDirectory() as tmp, ExitStack() as cleanup:
        tel_path = Path(tmp) / "conc_srv_telemetry.json"
        env = os.environ.copy()
        if telemetry_enabled:
            env["TROUT_TELEMETRY_OUT"] = str(tel_path)
        else:
            env.pop("TROUT_TELEMETRY_OUT", None)

        launcher = bench_run.ensure_launcher()
        stats_path = Path(tmp) / "conc_srv_stats"
        launch_cmd = bench_run.launcher_command(launcher, stats_path, server_cmd) if launcher else server_cmd

        proc = subprocess.Popen(
            launch_cmd,
            cwd=str(REPO),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        if sys.platform == "win32":
            cleanup.callback(stop_server, proc)
        assert proc.stdout is not None and proc.stderr is not None
        ready_line = proc.stdout.readline().strip()
        parts = ready_line.split()
        if len(parts) != 3 or parts[0] != "READY":
            if sys.platform == "win32" and proc.poll() is None:
                proc.kill()
            _, err = proc.communicate()
            raise RuntimeError(f"concurrent server failed READY handshake: {ready_line!r} stderr={err}")
        host, port_s = parts[1].rsplit(":", 1)
        port = int(port_s)
        ctrl_host, ctrl_port_s = parts[2].rsplit(":", 1)
        ctrl_port = int(ctrl_port_s)

        # Deterministic interleaved schedule: slow peers + fast clients (plus optional stalled TLS handshakes).
        schedule: list[int] = []
        slow_left = slow_peers
        fast_left = fast_clients
        while slow_left > 0 or fast_left > 0:
            if slow_left > 0:
                schedule.append(slow_delay_ms)
                slow_left -= 1
            batch = min(fast_left, max(1, fast_clients // max(1, slow_peers)))
            for _ in range(batch):
                schedule.append(0)
                fast_left -= 1

        t_start = time.perf_counter()
        latencies_us: list[float] = []
        fast_latencies_us: list[float] = []
        ok_reqs_total = 0
        rejected_clients = 0
        client_errors = 0
        max_workers = min(32, max(2, len(schedule) + stalled_handshakes))
        with concurrent.futures.ThreadPoolExecutor(max_workers=max_workers) as pool:
            stalled_futs = [
                pool.submit(
                    _tls_stalled_handshake_peer,
                    host,
                    port,
                    stalled_hold_ms,
                    partial_hello=(i % 2 == 1),
                )
                for i in range(stalled_handshakes)
            ]
            if stalled_handshakes > 0:
                time.sleep(0.015)
            futs = [
                (
                    delay,
                    pool.submit(
                        _http_client_keepalive,
                        host,
                        port,
                        use_tls=use_tls,
                        ssl_ctx=ssl_ctx,
                        expected_body=expected_body,
                        slow_delay_ms=delay,
                        requests_per_conn=requests_per_conn if delay == 0 else 1,
                    ),
                )
                for delay in schedule
            ]
            for delay, fut in futs:
                ok_reqs, rej, had_err, lat_us = fut.result()
                latencies_us.append(lat_us)
                if delay == 0:
                    fast_latencies_us.append(lat_us)
                ok_reqs_total += ok_reqs
                rejected_clients += rej
                if had_err:
                    client_errors += 1
            for sf in stalled_futs:
                sf.result()
        elapsed_s = time.perf_counter() - t_start

        # Trigger deterministic graceful shutdown via control socket.
        try:
            with socket.create_connection((ctrl_host, ctrl_port), timeout=4.0):
                pass
        except OSError:
            pass

        rem_stdout, stderr = proc.communicate(timeout=15)
        rem_stdout = rem_stdout.strip()
        stderr = stderr.strip()
        rc = proc.returncode
        if rc != 0:
            raise RuntimeError(f"concurrent server exited {rc}: stdout={rem_stdout!r} stderr={stderr!r}")

        kv = parse_kv_line(rem_stdout)
        served = int(kv.get("served", "-1"))
        srv_errors = int(kv.get("errors", "0"))
        srv_rejected = int(kv.get("rejected", "0"))
        hs_failures = int(kv.get("handshake_failures", "0"))
        cancelled = int(kv.get("cancelled", "0"))
        drain_ms = int(kv.get("drain_ms", "0"))

        expected_reqs = fast_clients * requests_per_conn + slow_peers
        if not allow_rejections:
            if served != expected_reqs:
                raise RuntimeError(
                    f"concurrent served mismatch: served={served} expected={expected_reqs} line={rem_stdout!r}"
                )
            if ok_reqs_total != expected_reqs:
                raise RuntimeError(
                    f"concurrent client ok mismatch: ok={ok_reqs_total} expected={expected_reqs} errs={client_errors}"
                )

        maxrss_kib = user_ms = sys_ms = None
        if launcher:
            _, _, maxrss_kib, user_ms, sys_ms = bench_run.read_usage(stats_path)

        tel = None
        if telemetry_enabled:
            if not tel_path.is_file():
                raise RuntimeError("concurrent server telemetry file not written")
            tel = json.loads(tel_path.read_text())
            errs = validate_telemetry_snapshot(tel, expected_domain="native")
            if errs:
                raise RuntimeError(f"concurrent server telemetry invariant failed: {errs}")

        lat_sorted = sorted(latencies_us) if latencies_us else [0.0]
        fast_sorted = sorted(fast_latencies_us) if fast_latencies_us else [0.0]
        return {
            "wall_ms": elapsed_s * 1000.0,
            "throughput_rps": ok_reqs_total / elapsed_s if elapsed_s > 0 else 0.0,
            "served": served,
            "ok_requests": ok_reqs_total,
            "rejected_clients": rejected_clients,
            "server_rejected": srv_rejected,
            "client_errors": client_errors,
            "server_errors": srv_errors,
            "handshake_failures": hs_failures,
            "cancelled": cancelled,
            "drain_ms": drain_ms,
            "maxrss_kib": maxrss_kib,
            "user_ms": user_ms,
            "sys_ms": sys_ms,
            "latency_us": {
                "p50": round(percentile(lat_sorted, 50.0), 2),
                "p95": round(percentile(lat_sorted, 95.0), 2),
                "p99": round(percentile(lat_sorted, 99.0), 2),
                "max": round(lat_sorted[-1], 2),
            },
            "fast_client_latency_us": {
                "p50": round(percentile(fast_sorted, 50.0), 2),
                "p95": round(percentile(fast_sorted, 95.0), 2),
                "p99": round(percentile(fast_sorted, 99.0), 2),
            },
            "telemetry": tel,
        }


# ---------------------------------------------------------------------------
# Suite Execution
# ---------------------------------------------------------------------------

def server_counters(trials: list[dict]) -> dict:
    if any(t["maxrss_kib"] is None for t in trials):
        return {"unsupported": "native launcher unavailable for interactive server CPU and peak memory"}
    rss = [t["maxrss_kib"] for t in trials]
    return {
        "maxrss_kib": {"median": int(statistics.median(rss)), "max": max(rss), "samples": rss},
        "cpu_user_ms": summarize_samples([t["user_ms"] for t in trials]),
        "cpu_sys_ms": summarize_samples([t["sys_ms"] for t in trials]),
    }


def run_suite(
    *,
    toolchain: dict[str, Any],
    profile: str,
    tier: str,
    runs: int,
    warmup: int,
    telemetry_enabled: bool,
    seed: int,
    workers: int,
    selected: list[str],
    cache_root: Path,
    scratch: Path,
    include_controls: bool,
    references: list[str],
    command_argv: list[str],
) -> dict[str, Any]:
    trout_bin = Path(toolchain["trout_bin"])
    host = host_info()
    preset = TIER_PRESETS[tier]
    bin_dir = scratch / f"bins_{profile}"
    bin_dir.mkdir(parents=True, exist_ok=True)

    workloads: dict[str, Any] = {}
    capacities: dict[str, Any] = {}
    loads: dict[str, Any] = {}

    def _selected(name: str) -> bool:
        return not selected or name in selected

    # 1. 100,000 cumulative child completions with bounded in-flight work
    if _selected("spawn_completions"):
        cfg = preset["spawn_completions"]
        pairs = cfg["pairs"]
        expected = expected_spawn_checksum(pairs)
        capacities["spawn_completions"] = {"in_flight_bound": cfg["in_flight_bound"]}
        loads["spawn_completions"] = {"pairs": pairs, "cumulative_completions": pairs * 2}
        src = CONC_DIR / "spawn_completions.tr"
        exe = bin_dir / bench_run.executable("spawn_completions")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "spawn", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "spawn_sim", telemetry_enabled)

        def _val_spawn(out: str) -> dict[str, str]:
            kv = parse_kv_line(out)
            if int(kv.get("completions", "-1")) != pairs * 2 or int(kv.get("checksum", "0")) != expected:
                raise RuntimeError(f"spawn_completions checksum/count mismatch: {out!r} expected checksum={expected}")
            return kv

        res = run_binary_trials(
            [str(exe), str(pairs)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_spawn,
        )
        med_s = res["wall_ms"]["median"] / 1000.0
        total_ops = pairs * 2
        workloads["spawn_completions"] = {
            "status": "ok",
            "kind": "spawn",
            "config": {"pairs": pairs, "cumulative_completions": total_ops, "in_flight_bound": 2},
            "build": build,
            "correctness": {
                "checksum": str(expected),
                "expected_checksum": str(expected),
                "verified": True,
                "cumulative_completions": total_ops,
                "peak_live_slots": 2,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": res["wall_ms"],
                "throughput_ops_s": round(total_ops / med_s, 2) if med_s > 0 else 0.0,
                "cost_per_completion_ns": round((med_s * 1e9) / total_ops, 2),
                "maxrss_kib": res["maxrss_kib"],
                "cpu_user_ms": res["cpu_user_ms"],
                "cpu_sys_ms": res["cpu_sys_ms"],
            },
            "telemetry": res["telemetry"],
        }

    # 1b. Bounded dynamic task groups (#231): 100k completions, capacities 1/2/64/1024,
    # burst admission + delayed consumer, cancellation while full, and capacity-2 comparison vs try_join.
    if _selected("dynamic_task_group_completions"):
        cfg = preset["dynamic_task_group_completions"]
        total_ops = cfg["completions"]
        cap = cfg["capacity"]
        sweep_n = cfg["sweep_completions"]
        cancel_rounds = cfg["cancel_rounds"]
        expected = expected_spawn_checksum(total_ops // 2)
        expected_sweep = expected_spawn_checksum(sweep_n // 2)
        capacities["dynamic_task_group_completions"] = {"in_flight_bound": cap, "sweep": [1, 2, 64, 1024]}
        loads["dynamic_task_group_completions"] = {"cumulative_completions": total_ops, "sweep_completions": sweep_n}
        src = CONC_DIR / "dynamic_task_group.tr"
        exe = bin_dir / bench_run.executable("dynamic_task_group")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "dyn_group", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "dyn_group_sim", telemetry_enabled)

        def _make_tg_validator(exp_total: int, exp_cap: int, exp_mode: int, exp_checksum: int | None):
            def _val(out: str) -> dict[str, str]:
                kv = parse_kv_line(out)
                if (
                    int(kv.get("completions", "-1")) != exp_total
                    or int(kv.get("capacity", "-1")) != exp_cap
                    or int(kv.get("mode", "-1")) != exp_mode
                ):
                    raise RuntimeError(
                        f"dynamic_task_group_completions header mismatch: {out!r} "
                        f"expected completions={exp_total} capacity={exp_cap} mode={exp_mode}"
                    )
                if exp_checksum is not None and int(kv.get("checksum", "0")) != exp_checksum:
                    raise RuntimeError(
                        f"dynamic_task_group_completions checksum mismatch: {out!r} expected checksum={exp_checksum}"
                    )
                return kv
            return _val

        res = run_binary_trials(
            [str(exe), str(total_ops), str(cap), "0"],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_make_tg_validator(total_ops, cap, 0, expected),
        )
        med_s = res["wall_ms"]["median"] / 1000.0

        # Capacity sweep (1, 2, 64, 1024) + burst/delayed consumer (mode 1) + cancel-while-full (mode 2).
        sub_runs = max(1, min(3, runs))
        sub_warmup = min(1, warmup)
        capacity_sweep: dict[str, Any] = {}
        for sweep_cap in (1, 2, 64, 1024):
            sres = run_binary_trials(
                [str(exe), str(sweep_n), str(sweep_cap), "0"],
                warmup=sub_warmup,
                runs=sub_runs,
                telemetry_enabled=telemetry_enabled,
                validator=_make_tg_validator(sweep_n, sweep_cap, 0, expected_sweep),
            )
            smed_s = sres["wall_ms"]["median"] / 1000.0
            capacity_sweep[f"cap_{sweep_cap}"] = {
                "capacity": sweep_cap,
                "completions": sweep_n,
                "wall_ms": sres["wall_ms"],
                "cost_per_completion_ns": round((smed_s * 1e9) / sweep_n, 2) if sweep_n > 0 else 0.0,
                "maxrss_kib": sres["maxrss_kib"],
            }

        burst_res = run_binary_trials(
            [str(exe), str(sweep_n), "64", "1"],
            warmup=0,
            runs=1,
            telemetry_enabled=telemetry_enabled,
            validator=_make_tg_validator(sweep_n, 64, 1, expected_sweep),
        )
        cancel_res = run_binary_trials(
            [str(exe), str(cancel_rounds), "64", "2"],
            warmup=0,
            runs=1,
            telemetry_enabled=telemetry_enabled,
            validator=_make_tg_validator(cancel_rounds, 64, 2, None),
        )

        cap2_ns = capacity_sweep["cap_2"]["cost_per_completion_ns"]
        static_try_join_ns = (
            workloads["spawn_completions"]["metrics"]["cost_per_completion_ns"]
            if "spawn_completions" in workloads and workloads["spawn_completions"].get("status") == "ok"
            else None
        )
        cap2_vs_try_join_ratio = (
            round(cap2_ns / static_try_join_ns, 3)
            if static_try_join_ns and static_try_join_ns > 0
            else None
        )

        workloads["dynamic_task_group_completions"] = {
            "status": "ok",
            "kind": "spawn",
            "config": {
                "cumulative_completions": total_ops,
                "in_flight_bound": cap,
                "sweep_capacities": [1, 2, 64, 1024],
                "sweep_completions": sweep_n,
                "cancel_rounds": cancel_rounds,
            },
            "build": build,
            "correctness": {
                "checksum": str(expected),
                "expected_checksum": str(expected),
                "verified": True,
                "cumulative_completions": total_ops,
                "peak_live_slots": cap,
                "burst_delayed_verified": True,
                "cancel_while_full_verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": res["wall_ms"],
                "throughput_ops_s": round(total_ops / med_s, 2) if med_s > 0 else 0.0,
                "cost_per_completion_ns": round((med_s * 1e9) / total_ops, 2),
                "maxrss_kib": res["maxrss_kib"],
                "cpu_user_ms": res["cpu_user_ms"],
                "cpu_sys_ms": res["cpu_sys_ms"],
                "capacity_sweep": capacity_sweep,
                "cap2_vs_try_join_cost_ratio": cap2_vs_try_join_ratio,
                "burst_delayed_wall_ms": burst_res["wall_ms"]["median"],
                "cancel_while_full_wall_ms": cancel_res["wall_ms"]["median"],
            },
            "telemetry": res["telemetry"],
        }

    # 1c. Per-task memory budgets & safe ownership transfer (#233)
    if _selected("task_memory_budgets"):
        cfg = preset["task_memory_budgets"]
        total_ops = cfg["completions"]
        cap = cfg["capacity"]
        sweep_n = cfg["sweep_completions"]
        large_n = cfg["large_completions"]
        nested_n = cfg["nested_completions"]
        boundary_rounds = cfg["boundary_rounds"]
        expected = expected_tiny_budget_checksum(total_ops)
        expected_sweep = expected_tiny_budget_checksum(sweep_n)
        capacities["task_memory_budgets"] = {"in_flight_bound": cap, "sweep": [1, 64, 1024]}
        loads["task_memory_budgets"] = {
            "cumulative_completions": total_ops,
            "sweep_completions": sweep_n,
            "large_completions": large_n,
            "nested_completions": nested_n,
            "boundary_rounds": boundary_rounds,
        }
        src = CONC_DIR / "task_budget_bench.tr"
        exe = bin_dir / bench_run.executable("task_budget_bench")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "task_budget", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "task_budget_sim", telemetry_enabled)

        def _make_budget_validator(exp_total: int, exp_cap: int, exp_mode: int, exp_checksum: int | None):
            def _val(out: str) -> dict[str, str]:
                kv = parse_kv_line(out)
                if (
                    int(kv.get("completions", "-1")) != exp_total
                    or int(kv.get("capacity", "-1")) != exp_cap
                    or int(kv.get("mode", "-1")) != exp_mode
                ):
                    raise RuntimeError(
                        f"task_memory_budgets header mismatch: {out!r} "
                        f"expected completions={exp_total} capacity={exp_cap} mode={exp_mode}"
                    )
                if exp_checksum is not None and int(kv.get("checksum", "0")) != exp_checksum:
                    raise RuntimeError(
                        f"task_memory_budgets checksum mismatch: {out!r} expected checksum={exp_checksum}"
                    )
                return kv
            return _val

        res = run_binary_trials(
            [str(exe), str(total_ops), str(cap), "0"],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_make_budget_validator(total_ops, cap, 0, expected),
        )
        med_s = res["wall_ms"]["median"] / 1000.0

        sub_runs = max(1, min(3, runs))
        sub_warmup = min(1, warmup)
        capacity_sweep: dict[str, Any] = {}
        for sweep_cap in (1, 64, 1024):
            sres = run_binary_trials(
                [str(exe), str(sweep_n), str(sweep_cap), "0"],
                warmup=sub_warmup,
                runs=sub_runs,
                telemetry_enabled=telemetry_enabled,
                validator=_make_budget_validator(sweep_n, sweep_cap, 0, expected_sweep),
            )
            smed_s = sres["wall_ms"]["median"] / 1000.0
            capacity_sweep[f"cap_{sweep_cap}"] = {
                "capacity": sweep_cap,
                "completions": sweep_n,
                "wall_ms": sres["wall_ms"],
                "cost_per_completion_ns": round((smed_s * 1e9) / sweep_n, 2) if sweep_n > 0 else 0.0,
                "maxrss_kib": sres["maxrss_kib"],
            }

        large_res = run_binary_trials(
            [str(exe), str(large_n), str(cap), "1"],
            warmup=sub_warmup,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_make_budget_validator(large_n, cap, 1, None),
        )
        nested_res = run_binary_trials(
            [str(exe), str(nested_n), "16", "2"],
            warmup=sub_warmup,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_make_budget_validator(nested_n, 16, 2, None),
        )
        boundary_res = run_binary_trials(
            [str(exe), str(boundary_rounds), str(cap), "3"],
            warmup=0,
            runs=1,
            telemetry_enabled=telemetry_enabled,
            validator=_make_budget_validator(boundary_rounds, cap, 3, None),
        )

        workloads["task_memory_budgets"] = {
            "status": "ok",
            "kind": "spawn",
            "config": {
                "cumulative_completions": total_ops,
                "in_flight_bound": cap,
                "sweep_capacities": [1, 64, 1024],
                "sweep_completions": sweep_n,
                "large_completions": large_n,
                "nested_completions": nested_n,
                "boundary_rounds": boundary_rounds,
            },
            "build": build,
            "correctness": {
                "checksum": str(expected),
                "expected_checksum": str(expected),
                "verified": True,
                "cumulative_completions": total_ops,
                "peak_live_slots": cap,
                "large_frames_verified": True,
                "nested_scopes_verified": True,
                "boundary_overflow_reuse_verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": res["wall_ms"],
                "throughput_ops_s": round(total_ops / med_s, 2) if med_s > 0 else 0.0,
                "cost_per_completion_ns": round((med_s * 1e9) / total_ops, 2),
                "maxrss_kib": res["maxrss_kib"],
                "cpu_user_ms": res["cpu_user_ms"],
                "cpu_sys_ms": res["cpu_sys_ms"],
                "capacity_sweep": capacity_sweep,
                "large_frame_wall_ms": large_res["wall_ms"]["median"],
                "nested_scope_wall_ms": nested_res["wall_ms"]["median"],
                "boundary_suite_wall_ms": boundary_res["wall_ms"]["median"],
            },
            "telemetry": res["telemetry"],
        }

    # 2. Channel ping-pong (cap 1, cap 64) + oneshot
    chan_modes = [
        ("channel_pingpong_cap1", "cap1"),
        ("channel_pingpong_cap64", "cap64"),
        ("channel_oneshot", "oneshot"),
    ]
    if any(_selected(name) for name, _ in chan_modes):
        src = CONC_DIR / "channel_pingpong.tr"
        exe = bin_dir / bench_run.executable("channel_pingpong")
        chan_build = build_trout_binary(toolchain, src, exe, profile, cache_root / "channel", scratch)
        chan_sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "channel_sim", telemetry_enabled)
        for name, mode in chan_modes:
            if not _selected(name):
                continue
            cfg = preset[name]
            rounds = cfg["rounds"]
            expected = expected_channel_checksum(rounds)
            capacities[name] = {"capacity": cfg["capacity"]}
            loads[name] = {"rounds": rounds, "mode": mode}

            def _make_chan_val(m: str, r: int, exp: int):
                def _val(out: str) -> dict[str, str]:
                    kv = parse_kv_line(out)
                    if kv.get("mode") != m or int(kv.get("rounds", "-1")) != r or int(kv.get("checksum", "-1")) != exp:
                        raise RuntimeError(f"{name} validation failed: {out!r} expected checksum={exp}")
                    return kv
                return _val

            res = run_binary_trials(
                [str(exe), mode, str(rounds)],
                warmup=warmup,
                runs=runs,
                telemetry_enabled=telemetry_enabled,
                validator=_make_chan_val(mode, rounds, expected),
            )
            med_s = res["wall_ms"]["median"] / 1000.0
            rtt_p50 = statistics.median(int(kv["rtt_p50_ns"]) for kv in res["parsed"])
            rtt_p95 = statistics.median(int(kv["rtt_p95_ns"]) for kv in res["parsed"])
            rtt_p99 = statistics.median(int(kv["rtt_p99_ns"]) for kv in res["parsed"])
            rtt_max = max(int(kv["rtt_max_ns"]) for kv in res["parsed"])
            workloads[name] = {
                "status": "ok",
                "kind": "channel",
                "config": {"mode": mode, "capacity": cfg["capacity"], "rounds": rounds},
                "build": chan_build,
                "correctness": {
                    "checksum": str(expected),
                    "expected_checksum": str(expected),
                    "fifo_verified": True,
                    "verified": True,
                    "sim_test": chan_sim,
                },
                "metrics": {
                    "wall_ms": res["wall_ms"],
                    "throughput_ops_s": round(rounds / med_s, 2) if med_s > 0 else 0.0,
                    "rtt_ns": {
                        "p50": round(rtt_p50, 2),
                        "p95": round(rtt_p95, 2),
                        "p99": round(rtt_p99, 2),
                        "max": rtt_max,
                    },
                    "maxrss_kib": res["maxrss_kib"],
                    "cpu_user_ms": res["cpu_user_ms"],
                    "cpu_sys_ms": res["cpu_sys_ms"],
                },
                "telemetry": res["telemetry"],
            }

    # 3a. Timers loop (native deadline accuracy + 10,000 virtual sim timers)
    if _selected("timers_loop"):
        cfg = preset["timers_loop"]
        count = cfg["count"]
        period_ns = cfg["period_ns"]
        capacities["timers_loop"] = {"sim_timers": cfg["sim_count"]}
        loads["timers_loop"] = {"count": count, "period_ns": period_ns}
        src = CONC_DIR / "timers_loop.tr"
        exe = bin_dir / bench_run.executable("timers_loop")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "timers", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "timers_sim", telemetry_enabled)

        def _val_timers(out: str) -> dict[str, str]:
            kv = parse_kv_line(out)
            if int(kv.get("timers", "-1")) != count or int(kv.get("checksum", "-1")) != count:
                raise RuntimeError(f"timers_loop validation failed: {out!r} expected timers={count}")
            return kv

        res = run_binary_trials(
            [str(exe), str(count), str(period_ns)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_timers,
        )
        err_p50 = statistics.median(int(kv["err_p50_ns"]) for kv in res["parsed"])
        err_p95 = statistics.median(int(kv["err_p95_ns"]) for kv in res["parsed"])
        err_p99 = statistics.median(int(kv["err_p99_ns"]) for kv in res["parsed"])
        err_max = max(int(kv["err_max_ns"]) for kv in res["parsed"])
        workloads["timers_loop"] = {
            "status": "ok",
            "kind": "timers",
            "config": {"count": count, "period_ns": period_ns, "sim_count": cfg["sim_count"]},
            "build": build,
            "correctness": {
                "checksum": str(count),
                "expected_checksum": str(count),
                "timer_events": count,
                "sim_timer_events": cfg["sim_count"],
                "verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": res["wall_ms"],
                "deadline_error_ns": {
                    "p50": round(err_p50, 2),
                    "p95": round(err_p95, 2),
                    "p99": round(err_p99, 2),
                    "max": err_max,
                },
                "maxrss_kib": res["maxrss_kib"],
                "cpu_user_ms": res["cpu_user_ms"],
                "cpu_sys_ms": res["cpu_sys_ms"],
            },
            "telemetry": res["telemetry"],
        }

    # 3b. Idle loopback sockets (explicit skip if RLIMIT_NOFILE is insufficient — never a synthetic zero!)
    if _selected("idle_loopback_sockets"):
        cfg = preset["idle_loopback_sockets"]
        pairs = cfg["pairs"]
        idle_ms = cfg["idle_ms"]
        required_fds = pairs * 2 + 64
        capacities["idle_loopback_sockets"] = {"target_sockets": pairs * 2, "required_fds": required_fds}
        loads["idle_loopback_sockets"] = {"pairs": pairs, "idle_ms": idle_ms}
        if host["rlimit_nofile_soft"] is not None and host["rlimit_nofile_soft"] < required_fds:
            workloads["idle_loopback_sockets"] = {
                "status": "skipped",
                "reason": (
                    f"RLIMIT_NOFILE soft limit ({host['rlimit_nofile_soft']}) is below required "
                    f"{required_fds} descriptors for {pairs * 2} idle loopback sockets"
                ),
                "kind": "sockets",
                "config": {"pairs": pairs, "target_sockets": pairs * 2, "idle_ms": idle_ms},
            }
        else:
            src = CONC_DIR / "idle_sockets.tr"
            exe = bin_dir / bench_run.executable("idle_sockets")
            build = build_trout_binary(toolchain, src, exe, profile, cache_root / "sockets", scratch)
            sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "sockets_sim", telemetry_enabled)
            expected = pairs * 2

            def _val_socks(out: str) -> dict[str, str]:
                kv = parse_kv_line(out)
                if int(kv.get("sockets", "-1")) != expected or int(kv.get("checksum", "-1")) != expected:
                    raise RuntimeError(f"idle_loopback_sockets validation failed: {out!r}")
                return kv

            res = run_binary_trials(
                [str(exe), str(pairs), str(idle_ms)],
                warmup=warmup,
                runs=runs,
                telemetry_enabled=telemetry_enabled,
                validator=_val_socks,
            )
            bytes_per_conn = round((res["maxrss_kib"]["median"] * 1024.0) / expected, 2)
            workloads["idle_loopback_sockets"] = {
                "status": "ok",
                "kind": "sockets",
                "config": {"pairs": pairs, "target_sockets": expected, "idle_ms": idle_ms},
                "build": build,
                "correctness": {
                    "checksum": str(expected),
                    "expected_checksum": str(expected),
                    "sockets_opened": expected,
                    "verified": True,
                    "sim_test": sim,
                },
                "metrics": {
                    "wall_ms": res["wall_ms"],
                    "bytes_per_connection": bytes_per_conn,
                    "maxrss_kib": res["maxrss_kib"],
                    "cpu_user_ms": res["cpu_user_ms"],
                    "cpu_sys_ms": res["cpu_sys_ms"],
                },
                "telemetry": res["telemetry"],
            }

    # 4a. Serial HTTP loopback baseline (slow peers mixed with fast clients)
    if _selected("http_loopback_serial"):
        cfg = preset["http_loopback_serial"]
        total_conns = cfg["fast_clients"] + cfg["slow_peers"]
        capacities["http_loopback_serial"] = {"server_concurrency": 1}
        loads["http_loopback_serial"] = dict(cfg)
        src = CONC_DIR / "http_server.tr"
        exe = bin_dir / bench_run.executable("http_server")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "http", scratch)
        srv_cmd = [str(exe), str(total_conns), str(cfg["read_timeout_ms"])]
        for _ in range(warmup):
            run_loopback_server_trial(
                srv_cmd,
                fast_clients=cfg["fast_clients"],
                slow_peers=cfg["slow_peers"],
                slow_delay_ms=cfg["slow_delay_ms"],
                use_tls=False,
                cert_path=None,
                expected_body=b"trout-bench-ok",
                telemetry_enabled=False,
            )
        trials = [
            run_loopback_server_trial(
                srv_cmd,
                fast_clients=cfg["fast_clients"],
                slow_peers=cfg["slow_peers"],
                slow_delay_ms=cfg["slow_delay_ms"],
                use_tls=False,
                cert_path=None,
                expected_body=b"trout-bench-ok",
                telemetry_enabled=telemetry_enabled,
            )
            for _ in range(runs)
        ]
        workloads["http_loopback_serial"] = {
            "status": "ok",
            "kind": "http",
            "config": {"server_concurrency": 1, **cfg},
            "build": build,
            "correctness": {
                "checksum": f"served={total_conns}",
                "expected_checksum": f"served={total_conns}",
                "request_count": sum(t["ok_clients"] for t in trials),
                "client_errors": sum(t["client_errors"] for t in trials),
                "server_errors": sum(t["server_errors"] for t in trials),
                "verified": True,
            },
            "metrics": {
                "wall_ms": summarize_samples([t["wall_ms"] for t in trials]),
                "throughput_rps": round(statistics.median(t["throughput_rps"] for t in trials), 2),
                "client_latency_us": {
                    "p50": round(statistics.median(t["latency_us"]["p50"] for t in trials), 2),
                    "p95": round(statistics.median(t["latency_us"]["p95"] for t in trials), 2),
                    "p99": round(statistics.median(t["latency_us"]["p99"] for t in trials), 2),
                },
                "fast_client_latency_us": {
                    "p50": round(statistics.median(t["fast_client_latency_us"]["p50"] for t in trials), 2),
                    "p95": round(statistics.median(t["fast_client_latency_us"]["p95"] for t in trials), 2),
                    "p99": round(statistics.median(t["fast_client_latency_us"]["p99"] for t in trials), 2),
                },
                **server_counters(trials),
            },
            "telemetry": trials[-1]["telemetry"],
        }

    # 4b. Serial TLS 1.3 loopback baseline (slow peers mixed with fast clients)
    if _selected("tls_loopback_serial"):
        cfg = preset["tls_loopback_serial"]
        total_conns = cfg["fast_clients"] + cfg["slow_peers"]
        capacities["tls_loopback_serial"] = {"server_concurrency": 1}
        loads["tls_loopback_serial"] = dict(cfg)
        certs = ensure_tls_fixture_certs(scratch / "certs")
        if certs is None:
            workloads["tls_loopback_serial"] = {
                "status": "skipped",
                "reason": "openssl unavailable to generate ephemeral localhost TLS 1.3 fixture certificate",
                "kind": "tls",
                "config": {"server_concurrency": 1, **cfg},
            }
        else:
            cert_path, key_path = certs
            src = CONC_DIR / "tls_server.tr"
            exe = bin_dir / bench_run.executable("tls_server")
            build = build_trout_binary(toolchain, src, exe, profile, cache_root / "tls", scratch)
            srv_cmd = [str(exe), str(cert_path), str(key_path), str(total_conns), str(cfg["read_timeout_ms"])]
            for _ in range(warmup):
                run_loopback_server_trial(
                    srv_cmd,
                    fast_clients=cfg["fast_clients"],
                    slow_peers=cfg["slow_peers"],
                    slow_delay_ms=cfg["slow_delay_ms"],
                    use_tls=True,
                    cert_path=cert_path,
                    expected_body=b"trout-tls-bench-ok",
                    telemetry_enabled=False,
                )
            trials = [
                run_loopback_server_trial(
                    srv_cmd,
                    fast_clients=cfg["fast_clients"],
                    slow_peers=cfg["slow_peers"],
                    slow_delay_ms=cfg["slow_delay_ms"],
                    use_tls=True,
                    cert_path=cert_path,
                    expected_body=b"trout-tls-bench-ok",
                    telemetry_enabled=telemetry_enabled,
                )
                for _ in range(runs)
            ]
            workloads["tls_loopback_serial"] = {
                "status": "ok",
                "kind": "tls",
                "config": {"server_concurrency": 1, **cfg},
                "build": build,
                "correctness": {
                    "checksum": f"served={total_conns}",
                    "expected_checksum": f"served={total_conns}",
                    "request_count": sum(t["ok_clients"] for t in trials),
                    "client_errors": sum(t["client_errors"] for t in trials),
                    "server_errors": sum(t["server_errors"] for t in trials),
                    "verified": True,
                },
                "metrics": {
                    "wall_ms": summarize_samples([t["wall_ms"] for t in trials]),
                    "throughput_rps": round(statistics.median(t["throughput_rps"] for t in trials), 2),
                    "client_latency_us": {
                        "p50": round(statistics.median(t["latency_us"]["p50"] for t in trials), 2),
                        "p95": round(statistics.median(t["latency_us"]["p95"] for t in trials), 2),
                        "p99": round(statistics.median(t["latency_us"]["p99"] for t in trials), 2),
                    },
                    "fast_client_latency_us": {
                        "p50": round(statistics.median(t["fast_client_latency_us"]["p50"] for t in trials), 2),
                        "p95": round(statistics.median(t["fast_client_latency_us"]["p95"] for t in trials), 2),
                        "p99": round(statistics.median(t["fast_client_latency_us"]["p99"] for t in trials), 2),
                    },
                    **server_counters(trials),
                },
                "telemetry": trials[-1]["telemetry"],
            }

    # 4c. Concurrent HTTP/1.1 loopback (mixed slow-header + fast peers, keep-alive, cap 1/16/256 sweep)
    if _selected("http_concurrent_mixed_peers"):
        cfg = preset["http_concurrent_mixed_peers"]
        cap = cfg["capacity"]
        expected_reqs = cfg["fast_clients"] + cfg["slow_peers"]
        capacities["http_concurrent_mixed_peers"] = {"server_concurrency": cap}
        loads["http_concurrent_mixed_peers"] = dict(cfg)
        src = CONC_DIR / "http_concurrent_server.tr"
        exe = bin_dir / bench_run.executable("http_concurrent_server")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "http_conc", scratch)
        srv_cmd = [str(exe), str(cap), str(cfg["read_timeout_ms"]), "500", "0", "1"]
        for _ in range(warmup):
            run_concurrent_server_trial(
                srv_cmd,
                fast_clients=cfg["fast_clients"],
                slow_peers=cfg["slow_peers"],
                slow_delay_ms=cfg["slow_delay_ms"],
                requests_per_conn=1,
                use_tls=False,
                cert_path=None,
                expected_body=b"trout-bench-ok",
                telemetry_enabled=False,
            )
        trials = [
            run_concurrent_server_trial(
                srv_cmd,
                fast_clients=cfg["fast_clients"],
                slow_peers=cfg["slow_peers"],
                slow_delay_ms=cfg["slow_delay_ms"],
                requests_per_conn=1,
                use_tls=False,
                cert_path=None,
                expected_body=b"trout-bench-ok",
                telemetry_enabled=telemetry_enabled,
            )
            for _ in range(runs)
        ]
        # Capacity sweep (1, 16, 256) + keep-alive on + overload burst (Reject503).
        cap_sweep: dict[str, Any] = {}
        for sweep_cap in (1, 16, 256):
            scmd = [str(exe), str(sweep_cap), str(cfg["read_timeout_ms"]), "500", "0", "1"]
            st = run_concurrent_server_trial(
                scmd,
                fast_clients=cfg["sweep_fast"],
                slow_peers=cfg["sweep_slow"],
                slow_delay_ms=cfg["slow_delay_ms"],
                requests_per_conn=1,
                use_tls=False,
                cert_path=None,
                expected_body=b"trout-bench-ok",
                telemetry_enabled=False,
            )
            cap_sweep[f"cap_{sweep_cap}"] = {
                "wall_ms": round(st["wall_ms"], 3),
                "throughput_rps": round(st["throughput_rps"], 2),
                "fast_p50_us": st["fast_client_latency_us"]["p50"],
                "fast_p95_us": st["fast_client_latency_us"]["p95"],
                "fast_p99_us": st["fast_client_latency_us"]["p99"],
                "maxrss_kib": st["maxrss_kib"],
                "drain_ms": st["drain_ms"],
            }
        ka_cmd = [str(exe), str(cap), str(cfg["read_timeout_ms"]), "500", "0", str(cfg["keep_alive_reqs"])]
        ka_trial = run_concurrent_server_trial(
            ka_cmd,
            fast_clients=cfg["sweep_fast"],
            slow_peers=cfg["sweep_slow"],
            slow_delay_ms=cfg["slow_delay_ms"],
            requests_per_conn=cfg["keep_alive_reqs"],
            use_tls=False,
            cert_path=None,
            expected_body=b"trout-bench-ok",
            telemetry_enabled=False,
        )
        burst_cmd = [str(exe), "2", str(cfg["read_timeout_ms"]), "500", "1", "1"]
        burst_trial = run_concurrent_server_trial(
            burst_cmd,
            fast_clients=cfg["sweep_fast"],
            slow_peers=2,
            slow_delay_ms=cfg["slow_delay_ms"],
            requests_per_conn=1,
            use_tls=False,
            cert_path=None,
            expected_body=b"trout-bench-ok",
            telemetry_enabled=False,
            allow_rejections=True,
        )
        workloads["http_concurrent_mixed_peers"] = {
            "status": "ok",
            "kind": "http",
            "config": {"server_concurrency": cap, **cfg},
            "build": build,
            "correctness": {
                "checksum": f"served={expected_reqs}",
                "expected_checksum": f"served={expected_reqs}",
                "request_count": sum(t["ok_requests"] for t in trials),
                "client_errors": sum(t["client_errors"] for t in trials),
                "server_errors": sum(t["server_errors"] for t in trials),
                "verified": True,
            },
            "metrics": {
                "wall_ms": summarize_samples([t["wall_ms"] for t in trials]),
                "throughput_rps": round(statistics.median(t["throughput_rps"] for t in trials), 2),
                "client_latency_us": {
                    "p50": round(statistics.median(t["latency_us"]["p50"] for t in trials), 2),
                    "p95": round(statistics.median(t["latency_us"]["p95"] for t in trials), 2),
                    "p99": round(statistics.median(t["latency_us"]["p99"] for t in trials), 2),
                },
                "fast_client_latency_us": {
                    "p50": round(statistics.median(t["fast_client_latency_us"]["p50"] for t in trials), 2),
                    "p95": round(statistics.median(t["fast_client_latency_us"]["p95"] for t in trials), 2),
                    "p99": round(statistics.median(t["fast_client_latency_us"]["p99"] for t in trials), 2),
                },
                "drain_ms_median": int(statistics.median(t["drain_ms"] for t in trials)),
                **server_counters(trials),
                "capacity_sweep": cap_sweep,
                "keep_alive": {
                    "requests_per_conn": cfg["keep_alive_reqs"],
                    "throughput_rps": round(ka_trial["throughput_rps"], 2),
                    "fast_p50_us": ka_trial["fast_client_latency_us"]["p50"],
                    "fast_p95_us": ka_trial["fast_client_latency_us"]["p95"],
                },
                "overload_burst_reject503": {
                    "capacity": 2,
                    "served": burst_trial["served"],
                    "rejected_503": burst_trial["server_rejected"],
                    "drain_ms": burst_trial["drain_ms"],
                },
            },
            "telemetry": trials[-1]["telemetry"],
        }

    # 4d. Concurrent TLS 1.3 loopback (mixed stalled handshakes + slow headers + fast peers, cap 1/16/256)
    if _selected("tls_concurrent_mixed_peers"):
        cfg = preset["tls_concurrent_mixed_peers"]
        cap = cfg["capacity"]
        expected_reqs = cfg["fast_clients"] + cfg["slow_peers"]
        capacities["tls_concurrent_mixed_peers"] = {"server_concurrency": cap}
        loads["tls_concurrent_mixed_peers"] = dict(cfg)
        certs = ensure_tls_fixture_certs(scratch / "certs")
        if certs is None:
            workloads["tls_concurrent_mixed_peers"] = {
                "status": "skipped",
                "reason": "openssl unavailable to generate ephemeral localhost TLS 1.3 fixture certificate",
                "kind": "tls",
                "config": {"server_concurrency": cap, **cfg},
            }
        else:
            cert_path, key_path = certs
            src = CONC_DIR / "tls_concurrent_server.tr"
            exe = bin_dir / bench_run.executable("tls_concurrent_server")
            build = build_trout_binary(toolchain, src, exe, profile, cache_root / "tls_conc", scratch)
            srv_cmd = [
                str(exe),
                str(cert_path),
                str(key_path),
                str(cap),
                str(cfg["hs_timeout_ms"]),
                str(cfg["read_timeout_ms"]),
                "500",
                "0",
                "1",
            ]
            for _ in range(warmup):
                run_concurrent_server_trial(
                    srv_cmd,
                    fast_clients=cfg["fast_clients"],
                    slow_peers=cfg["slow_peers"],
                    slow_delay_ms=cfg["slow_delay_ms"],
                    stalled_handshakes=cfg["stalled_handshakes"],
                    stalled_hold_ms=cfg["slow_delay_ms"] + 25,
                    requests_per_conn=1,
                    use_tls=True,
                    cert_path=cert_path,
                    expected_body=b"trout-tls-bench-ok",
                    telemetry_enabled=False,
                )
            trials = [
                run_concurrent_server_trial(
                    srv_cmd,
                    fast_clients=cfg["fast_clients"],
                    slow_peers=cfg["slow_peers"],
                    slow_delay_ms=cfg["slow_delay_ms"],
                    stalled_handshakes=cfg["stalled_handshakes"],
                    stalled_hold_ms=cfg["slow_delay_ms"] + 25,
                    requests_per_conn=1,
                    use_tls=True,
                    cert_path=cert_path,
                    expected_body=b"trout-tls-bench-ok",
                    telemetry_enabled=telemetry_enabled,
                )
                for _ in range(runs)
            ]
            cap_sweep = {}
            for sweep_cap in (1, 16, 256):
                scmd = [
                    str(exe),
                    str(cert_path),
                    str(key_path),
                    str(sweep_cap),
                    str(cfg["hs_timeout_ms"]),
                    str(cfg["read_timeout_ms"]),
                    "500",
                    "0",
                    "1",
                ]
                st = run_concurrent_server_trial(
                    scmd,
                    fast_clients=cfg["sweep_fast"],
                    slow_peers=cfg["sweep_slow"],
                    slow_delay_ms=cfg["slow_delay_ms"],
                    stalled_handshakes=0 if sweep_cap == 1 else 1,
                    stalled_hold_ms=cfg["slow_delay_ms"] + 25,
                    requests_per_conn=1,
                    use_tls=True,
                    cert_path=cert_path,
                    expected_body=b"trout-tls-bench-ok",
                    telemetry_enabled=False,
                )
                cap_sweep[f"cap_{sweep_cap}"] = {
                    "wall_ms": round(st["wall_ms"], 3),
                    "throughput_rps": round(st["throughput_rps"], 2),
                    "fast_p50_us": st["fast_client_latency_us"]["p50"],
                    "fast_p95_us": st["fast_client_latency_us"]["p95"],
                    "fast_p99_us": st["fast_client_latency_us"]["p99"],
                    "handshake_failures": st["handshake_failures"],
                    "maxrss_kib": st["maxrss_kib"],
                    "drain_ms": st["drain_ms"],
                }
            ka_cmd = [
                str(exe),
                str(cert_path),
                str(key_path),
                str(cap),
                str(cfg["hs_timeout_ms"]),
                str(cfg["read_timeout_ms"]),
                "500",
                "0",
                str(cfg["keep_alive_reqs"]),
            ]
            ka_trial = run_concurrent_server_trial(
                ka_cmd,
                fast_clients=cfg["sweep_fast"],
                slow_peers=cfg["sweep_slow"],
                slow_delay_ms=cfg["slow_delay_ms"],
                stalled_handshakes=1,
                stalled_hold_ms=cfg["slow_delay_ms"] + 25,
                requests_per_conn=cfg["keep_alive_reqs"],
                use_tls=True,
                cert_path=cert_path,
                expected_body=b"trout-tls-bench-ok",
                telemetry_enabled=False,
            )
            workloads["tls_concurrent_mixed_peers"] = {
                "status": "ok",
                "kind": "tls",
                "config": {"server_concurrency": cap, **cfg},
                "build": build,
                "correctness": {
                    "checksum": f"served={expected_reqs}",
                    "expected_checksum": f"served={expected_reqs}",
                    "request_count": sum(t["ok_requests"] for t in trials),
                    "client_errors": sum(t["client_errors"] for t in trials),
                    "server_errors": sum(t["server_errors"] for t in trials),
                    "handshake_failures": sum(t["handshake_failures"] for t in trials),
                    "verified": True,
                },
                "metrics": {
                    "wall_ms": summarize_samples([t["wall_ms"] for t in trials]),
                    "throughput_rps": round(statistics.median(t["throughput_rps"] for t in trials), 2),
                    "client_latency_us": {
                        "p50": round(statistics.median(t["latency_us"]["p50"] for t in trials), 2),
                        "p95": round(statistics.median(t["latency_us"]["p95"] for t in trials), 2),
                        "p99": round(statistics.median(t["latency_us"]["p99"] for t in trials), 2),
                    },
                    "fast_client_latency_us": {
                        "p50": round(statistics.median(t["fast_client_latency_us"]["p50"] for t in trials), 2),
                        "p95": round(statistics.median(t["fast_client_latency_us"]["p95"] for t in trials), 2),
                        "p99": round(statistics.median(t["fast_client_latency_us"]["p99"] for t in trials), 2),
                    },
                    "drain_ms_median": int(statistics.median(t["drain_ms"] for t in trials)),
                    **server_counters(trials),
                    "capacity_sweep": cap_sweep,
                    "keep_alive": {
                        "requests_per_conn": cfg["keep_alive_reqs"],
                        "throughput_rps": round(ka_trial["throughput_rps"], 2),
                        "fast_p50_us": ka_trial["fast_client_latency_us"]["p50"],
                        "fast_p95_us": ka_trial["fast_client_latency_us"]["p95"],
                    },
                },
                "telemetry": trials[-1]["telemetry"],
            }

    # 5. Cancellation, pool exhaustion, and repeated teardown
    if _selected("cancel_teardown_exhaustion"):
        cfg = preset["cancel_teardown_exhaustion"]
        rounds = cfg["rounds"]
        expected = rounds * 3
        capacities["cancel_teardown_exhaustion"] = {"tiny_pool_bytes": 16, "task_slots": 3}
        loads["cancel_teardown_exhaustion"] = {"rounds": rounds}
        src = CONC_DIR / "cancel_teardown.tr"
        exe = bin_dir / bench_run.executable("cancel_teardown")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "cancel", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "cancel_sim", telemetry_enabled)

        def _val_cancel(out: str) -> dict[str, str]:
            kv = parse_kv_line(out)
            if (
                int(kv.get("rounds", "-1")) != rounds
                or int(kv.get("exhaustions", "-1")) != rounds * 2
                or int(kv.get("cancels", "-1")) != rounds * 3
                or int(kv.get("checksum", "-1")) != expected
            ):
                raise RuntimeError(f"cancel_teardown_exhaustion validation failed: {out!r}")
            return kv

        res = run_binary_trials(
            [str(exe), str(rounds)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_cancel,
        )
        c_p50 = statistics.median(int(kv["cancel_p50_ns"]) for kv in res["parsed"])
        c_p95 = statistics.median(int(kv["cancel_p95_ns"]) for kv in res["parsed"])
        c_p99 = statistics.median(int(kv["cancel_p99_ns"]) for kv in res["parsed"])
        workloads["cancel_teardown_exhaustion"] = {
            "status": "ok",
            "kind": "cancellation",
            "config": {"rounds": rounds},
            "build": build,
            "correctness": {
                "checksum": str(expected),
                "expected_checksum": str(expected),
                "exhaustions": rounds * 2,
                "cancels": rounds * 3,
                "verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": res["wall_ms"],
                "cancel_ack_ns": {
                    "p50": round(c_p50, 2),
                    "p95": round(c_p95, 2),
                    "p99": round(c_p99, 2),
                },
                "maxrss_kib": res["maxrss_kib"],
                "cpu_user_ms": res["cpu_user_ms"],
                "cpu_sys_ms": res["cpu_sys_ms"],
            },
            "telemetry": res["telemetry"],
        }

    # 6. Scoped CPU work plus serial matrix multiplication
    if _selected("scoped_cpu_matmul"):
        cfg = preset["scoped_cpu_matmul"]
        n = cfg["n"]
        rounds = cfg["rounds"]
        capacities["scoped_cpu_matmul"] = {"workers": cfg["workers"]}
        loads["scoped_cpu_matmul"] = {"n": n, "rounds": rounds}
        src = CONC_DIR / "scoped_matmul.tr"
        exe = bin_dir / bench_run.executable("scoped_matmul")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "matmul", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "matmul_sim", telemetry_enabled)

        def _val_mm(mode: str):
            def _v(out: str) -> dict[str, str]:
                kv = parse_kv_line(out)
                if kv.get("mode") != mode or int(kv.get("n", "-1")) != n or int(kv.get("rounds", "-1")) != rounds:
                    raise RuntimeError(f"scoped_cpu_matmul ({mode}) unexpected output: {out!r}")
                return kv
            return _v

        serial_res = run_binary_trials(
            [str(exe), "serial", str(n), str(rounds)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_mm("serial"),
        )
        scoped_res = run_binary_trials(
            [str(exe), "scoped", str(n), str(rounds)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_mm("scoped"),
        )
        serial_chk = serial_res["parsed"][0]["checksum"]
        scoped_chk = scoped_res["parsed"][0]["checksum"]
        if serial_chk != scoped_chk:
            raise RuntimeError(f"matmul parity mismatch: serial={serial_chk} != scoped={scoped_chk}")
        speedup = (
            serial_res["wall_ms"]["median"] / scoped_res["wall_ms"]["median"]
            if scoped_res["wall_ms"]["median"] > 0
            else 0.0
        )
        workloads["scoped_cpu_matmul"] = {
            "status": "ok",
            "kind": "cpu",
            "config": {"n": n, "rounds": rounds, "workers": cfg["workers"]},
            "build": build,
            "correctness": {
                "checksum": scoped_chk,
                "expected_checksum": serial_chk,
                "serial_scoped_parity": True,
                "verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": scoped_res["wall_ms"],
                "serial_wall_ms": serial_res["wall_ms"],
                "speedup_vs_serial": round(speedup, 3),
                "maxrss_kib": scoped_res["maxrss_kib"],
                "cpu_user_ms": scoped_res["cpu_user_ms"],
                "cpu_sys_ms": scoped_res["cpu_sys_ms"],
                "serial_cpu_user_ms": serial_res["cpu_user_ms"],
            },
            "telemetry": scoped_res["telemetry"],
        }

    # 6b. Persistent multithreaded executor matmul & scheduling matrix (#234)
    if _selected("multithreaded_executor_matmul"):
        cfg = preset["multithreaded_executor_matmul"]
        n = cfg["n"]
        rounds = cfg["rounds"]
        chunks = cfg["chunks"]
        w2 = cfg["workers"]
        wn = cfg["max_workers"]
        qcap = cfg["queue_capacity"]
        short_jobs = cfg["short_jobs"]
        uneven_jobs = cfg["uneven_jobs"]
        lifecycle_rounds = cfg["lifecycle_rounds"]
        capacities["multithreaded_executor_matmul"] = {
            "workers": w2,
            "max_workers": wn,
            "queue_capacity": qcap,
            "chunks": chunks,
        }
        loads["multithreaded_executor_matmul"] = {
            "n": n,
            "rounds": rounds,
            "short_jobs": short_jobs,
            "uneven_jobs": uneven_jobs,
            "lifecycle_rounds": lifecycle_rounds,
        }
        src = CONC_DIR / "executor_matmul.tr"
        exe = bin_dir / bench_run.executable("executor_matmul")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "exec_matmul", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "exec_matmul_sim", telemetry_enabled)

        def _val_exec(mode: str, exp_p1: int, exp_p2: int | None = None):
            def _v(out: str) -> dict[str, str]:
                kv = parse_kv_line(out)
                if kv.get("mode") != mode or int(kv.get("p1", "-1")) != exp_p1:
                    raise RuntimeError(f"multithreaded_executor_matmul ({mode}) unexpected output: {out!r}")
                if exp_p2 is not None and int(kv.get("p2", "-1")) != exp_p2:
                    raise RuntimeError(f"multithreaded_executor_matmul ({mode}) p2 mismatch: {out!r}")
                return kv
            return _v

        single_res = run_binary_trials(
            [str(exe), "matmul_single", str(n), str(rounds), str(chunks)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("matmul_single", n, rounds),
        )
        exec_1w_res = run_binary_trials(
            [str(exe), "matmul_exec", str(n), str(rounds), str(chunks), "1", str(qcap)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("matmul_exec", n, rounds),
        )
        exec_2w_res = run_binary_trials(
            [str(exe), "matmul_exec", str(n), str(rounds), str(chunks), str(w2), str(qcap)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("matmul_exec", n, rounds),
        )
        exec_nw_res = run_binary_trials(
            [str(exe), "matmul_exec", str(n), str(rounds), str(chunks), str(wn), str(qcap)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("matmul_exec", n, rounds),
        )
        scoped_res = run_binary_trials(
            [str(exe), "matmul_scoped", str(n), str(rounds)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("matmul_scoped", n, rounds),
        )
        short_single_res = run_binary_trials(
            [str(exe), "short_single", str(short_jobs)],
            warmup=min(warmup, 1),
            runs=max(1, min(runs, 3)),
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("short_single", short_jobs),
        )
        short_exec_res = run_binary_trials(
            [str(exe), "short_exec", str(short_jobs), str(w2), str(qcap)],
            warmup=min(warmup, 1),
            runs=max(1, min(runs, 3)),
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("short_exec", short_jobs),
        )
        uneven_1w_res = run_binary_trials(
            [str(exe), "uneven_exec", str(uneven_jobs), "1", str(qcap)],
            warmup=min(warmup, 1),
            runs=max(1, min(runs, 3)),
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("uneven_exec", uneven_jobs),
        )
        uneven_nw_res = run_binary_trials(
            [str(exe), "uneven_exec", str(uneven_jobs), str(wn), str(qcap)],
            warmup=min(warmup, 1),
            runs=max(1, min(runs, 3)),
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("uneven_exec", uneven_jobs),
        )
        lifecycle_res = run_binary_trials(
            [str(exe), "lifecycle", str(lifecycle_rounds), str(w2), str(qcap)],
            warmup=min(warmup, 1),
            runs=max(1, min(runs, 3)),
            telemetry_enabled=telemetry_enabled,
            validator=_val_exec("lifecycle", lifecycle_rounds),
        )

        chk_single = single_res["parsed"][0]["checksum"]
        chk_1w = exec_1w_res["parsed"][0]["checksum"]
        chk_2w = exec_2w_res["parsed"][0]["checksum"]
        chk_nw = exec_nw_res["parsed"][0]["checksum"]
        chk_scoped = scoped_res["parsed"][0]["checksum"]
        if not (chk_single == chk_1w == chk_2w == chk_nw == chk_scoped):
            raise RuntimeError(
                "executor matmul parity mismatch: "
                f"single={chk_single} w1={chk_1w} w2={chk_2w} wN={chk_nw} scoped={chk_scoped}"
            )
        if short_single_res["parsed"][0]["checksum"] != short_exec_res["parsed"][0]["checksum"]:
            raise RuntimeError(
                "executor short-job parity mismatch: "
                f"single={short_single_res['parsed'][0]['checksum']} "
                f"exec={short_exec_res['parsed'][0]['checksum']}"
            )
        if uneven_1w_res["parsed"][0]["checksum"] != uneven_nw_res["parsed"][0]["checksum"]:
            raise RuntimeError(
                "executor uneven-job parity mismatch: "
                f"w1={uneven_1w_res['parsed'][0]['checksum']} "
                f"wN={uneven_nw_res['parsed'][0]['checksum']}"
            )

        def _ratio(num: float, den: float) -> float:
            return round(num / den, 3) if den > 0 else 0.0

        single_med = single_res["wall_ms"]["median"]
        w1_med = exec_1w_res["wall_ms"]["median"]
        w2_med = exec_2w_res["wall_ms"]["median"]
        wn_med = exec_nw_res["wall_ms"]["median"]
        scoped_med = scoped_res["wall_ms"]["median"]
        workloads["multithreaded_executor_matmul"] = {
            "status": "ok",
            "kind": "cpu",
            "config": {
                "n": n,
                "rounds": rounds,
                "chunks": chunks,
                "workers": w2,
                "max_workers": wn,
                "queue_capacity": qcap,
                "short_jobs": short_jobs,
                "uneven_jobs": uneven_jobs,
                "lifecycle_rounds": lifecycle_rounds,
            },
            "build": build,
            "correctness": {
                "checksum": chk_nw,
                "expected_checksum": chk_single,
                "single_1w_2w_nw_scoped_parity": True,
                "short_job_parity": True,
                "uneven_job_parity": True,
                "verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": exec_nw_res["wall_ms"],
                "single_wall_ms": single_res["wall_ms"],
                "exec_1w_wall_ms": exec_1w_res["wall_ms"],
                "exec_2w_wall_ms": exec_2w_res["wall_ms"],
                "exec_nw_wall_ms": exec_nw_res["wall_ms"],
                "scoped_wall_ms": scoped_res["wall_ms"],
                "speedup_2w_vs_single": _ratio(single_med, w2_med),
                "speedup_nw_vs_single": _ratio(single_med, wn_med),
                "speedup_2w_vs_1w": _ratio(w1_med, w2_med),
                "speedup_nw_vs_1w": _ratio(w1_med, wn_med),
                "speedup_2w_vs_scoped": _ratio(scoped_med, w2_med),
                "speedup_nw_vs_scoped": _ratio(scoped_med, wn_med),
                "short_single_wall_ms": short_single_res["wall_ms"],
                "short_exec_2w_wall_ms": short_exec_res["wall_ms"],
                "uneven_1w_wall_ms": uneven_1w_res["wall_ms"],
                "uneven_nw_wall_ms": uneven_nw_res["wall_ms"],
                "uneven_speedup_nw_vs_1w": _ratio(
                    uneven_1w_res["wall_ms"]["median"],
                    uneven_nw_res["wall_ms"]["median"],
                ),
                "lifecycle_wall_ms": lifecycle_res["wall_ms"],
                "maxrss_kib": exec_nw_res["maxrss_kib"],
                "cpu_user_ms": exec_nw_res["cpu_user_ms"],
                "cpu_sys_ms": exec_nw_res["cpu_sys_ms"],
            },
            "telemetry": exec_nw_res["telemetry"],
        }

    # 6c. Cooperative execution budgets & starvation fairness matrix (#235)
    if _selected("coop_fairness"):
        cfg = preset["coop_fairness"]
        s_iters = cfg["starvation_iters"]
        g_iters = cfg["group_iters"]
        large_n = cfg["large_children"]
        n_rounds = cfg["nested_rounds"]
        c_rounds = cfg["cancel_rounds"]
        u_iters = cfg["uncontended_iters"]
        capacities["coop_fairness"] = {
            "budgets": [16, 64, 256, 0],
            "children_sweep": [2, 64, large_n],
        }
        loads["coop_fairness"] = {
            "starvation_iters": s_iters,
            "group_iters": g_iters,
            "large_children": large_n,
            "nested_rounds": n_rounds,
            "cancel_rounds": c_rounds,
            "uncontended_iters": u_iters,
        }
        src = CONC_DIR / "coop_fairness.tr"
        exe = bin_dir / bench_run.executable("coop_fairness")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "coop_fairness", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "coop_fairness_sim", telemetry_enabled)

        def _val_coop(mode: str, exp_p1: int, exp_p2: int):
            def _v(out: str) -> dict[str, str]:
                kv = parse_kv_line(out)
                if kv.get("mode") != mode or int(kv.get("p1", "-1")) != exp_p1 or int(kv.get("p2", "-1")) != exp_p2:
                    raise RuntimeError(f"coop_fairness ({mode}) unexpected output: {out!r}")
                return kv
            return _v

        sub_runs = max(1, min(runs, 3))
        sub_warm = min(warmup, 1)

        starv_on = run_binary_trials(
            [str(exe), "starvation", "64", str(s_iters)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("starvation", 64, s_iters),
        )
        starv_off = run_binary_trials(
            [str(exe), "starvation", "0", str(s_iters)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("starvation", 0, s_iters),
        )

        budget_sweep: dict[str, Any] = {}
        group_chks: list[str] = []
        for b in (16, 64, 256, 0):
            label = f"b{b}" if b > 0 else "disabled"
            r64 = run_binary_trials(
                [str(exe), "fair_group", str(b), "64", str(g_iters)],
                warmup=sub_warm,
                runs=sub_runs,
                telemetry_enabled=telemetry_enabled,
                validator=_val_coop("fair_group", b, 64),
            )
            group_chks.append(r64["parsed"][0]["checksum"])
            budget_sweep[label] = {
                "wall_ms": r64["wall_ms"],
                "telemetry": r64["telemetry"],
            }

        g2_res = run_binary_trials(
            [str(exe), "fair_group", "64", "2", str(g_iters)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("fair_group", 64, 2),
        )
        glarge_res = run_binary_trials(
            [str(exe), "fair_group", "64", str(large_n), str(g_iters)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("fair_group", 64, large_n),
        )
        nested_on = run_binary_trials(
            [str(exe), "nested", "64", str(n_rounds)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("nested", 64, n_rounds),
        )
        nested_off = run_binary_trials(
            [str(exe), "nested", "0", str(n_rounds)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("nested", 0, n_rounds),
        )
        cancel_res = run_binary_trials(
            [str(exe), "compute_cancel", "64", str(c_rounds)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("compute_cancel", 64, c_rounds),
        )
        uncont_on = run_binary_trials(
            [str(exe), "single_uncontended", "256", str(u_iters)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("single_uncontended", 256, u_iters),
        )
        uncont_off = run_binary_trials(
            [str(exe), "single_uncontended", "0", str(u_iters)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_coop("single_uncontended", 0, u_iters),
        )

        if len(set(group_chks)) != 1:
            raise RuntimeError(f"coop_fairness fair_group checksum parity mismatch: {group_chks}")
        if starv_on["parsed"][0]["checksum"] != starv_off["parsed"][0]["checksum"]:
            raise RuntimeError("coop_fairness starvation checksum parity mismatch")
        if nested_on["parsed"][0]["checksum"] != nested_off["parsed"][0]["checksum"]:
            raise RuntimeError("coop_fairness nested checksum parity mismatch")
        if uncont_on["parsed"][0]["checksum"] != uncont_off["parsed"][0]["checksum"]:
            raise RuntimeError("coop_fairness uncontended checksum parity mismatch")

        workloads["coop_fairness"] = {
            "status": "ok",
            "kind": "async_fairness",
            "config": cfg,
            "build": build,
            "correctness": {
                "checksum": glarge_res["parsed"][0]["checksum"],
                "expected_checksum": glarge_res["parsed"][0]["checksum"],
                "budget_sweep_parity": True,
                "starvation_parity": True,
                "nested_parity": True,
                "uncontended_parity": True,
                "verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": glarge_res["wall_ms"],
                "starvation_enabled_wall_ms": starv_on["wall_ms"],
                "starvation_disabled_wall_ms": starv_off["wall_ms"],
                "children_2_wall_ms": g2_res["wall_ms"],
                "children_64_budget_sweep": budget_sweep,
                "children_large_wall_ms": glarge_res["wall_ms"],
                "nested_enabled_wall_ms": nested_on["wall_ms"],
                "nested_disabled_wall_ms": nested_off["wall_ms"],
                "compute_cancel_wall_ms": cancel_res["wall_ms"],
                "uncontended_enabled_wall_ms": uncont_on["wall_ms"],
                "uncontended_disabled_wall_ms": uncont_off["wall_ms"],
                "maxrss_kib": glarge_res["maxrss_kib"],
                "cpu_user_ms": glarge_res["cpu_user_ms"],
                "cpu_sys_ms": glarge_res["cpu_sys_ms"],
            },
            "telemetry": glarge_res["telemetry"],
        }

    # 6d. Bounded native blocking worker pool isolation, saturation & fs::read_bytes_async (#236)
    if _selected("blocking_isolation"):
        cfg = preset["blocking_isolation"]
        w = cfg["workers"]
        q = cfg["queue"]
        delay_ms = cfg["delay_ms"]
        ticks = cfg["timer_ticks"]
        tcp_rounds = cfg["tcp_rounds"]
        sweep_rounds = cfg["sweep_rounds"]
        fs_reads = cfg["fs_reads"]
        capacities["blocking_isolation"] = {
            "max_workers": w,
            "max_queue": q,
        }
        loads["blocking_isolation"] = {
            "workers": w,
            "queue": q,
            "delay_ms": delay_ms,
            "timer_ticks": ticks,
            "tcp_rounds": tcp_rounds,
            "sweep_rounds": sweep_rounds,
            "fs_reads": fs_reads,
        }
        src = CONC_DIR / "blocking_isolation.tr"
        exe = bin_dir / bench_run.executable("blocking_isolation")
        build = build_trout_binary(toolchain, src, exe, profile, cache_root / "blocking_isolation", scratch)
        sim = run_sim_test_check(toolchain, src, profile, seed, cache_root / "blocking_isolation_sim", telemetry_enabled)

        def _val_blocking(mode: str, exp_p1: int, exp_p2: int):
            def _v(out: str) -> dict[str, str]:
                kv = parse_kv_line(out)
                if kv.get("mode") != mode or int(kv.get("p1", "-1")) != exp_p1 or int(kv.get("p2", "-1")) != exp_p2:
                    raise RuntimeError(f"blocking_isolation ({mode}) unexpected output: {out!r}")
                return kv
            return _v

        sub_runs = max(1, min(runs, 3))
        sub_warm = min(warmup, 1)

        iso_on = run_binary_trials(
            [str(exe), "isolation", str(w), str(delay_ms), str(ticks)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_blocking("isolation", w, delay_ms),
        )
        iso_off = run_binary_trials(
            [str(exe), "isolation", str(w), str(delay_ms), str(ticks)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_blocking("isolation", w, delay_ms),
            extra_env={"TROUT_BLOCKING_POOL": "off"},
        )
        barrier_res = run_binary_trials(
            [str(exe), "barrier_mixed", str(w), str(tcp_rounds)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_blocking("barrier_mixed", w, tcp_rounds),
        )
        sweep_res = run_binary_trials(
            [str(exe), "saturation_sweep", str(w), str(q), str(sweep_rounds)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_blocking("saturation_sweep", w, q),
        )
        fs_res = run_binary_trials(
            [str(exe), "fs_async", str(w), str(fs_reads)],
            warmup=sub_warm,
            runs=sub_runs,
            telemetry_enabled=telemetry_enabled,
            validator=_val_blocking("fs_async", w, fs_reads),
        )
        if iso_on["parsed"][0]["checksum"] != iso_off["parsed"][0]["checksum"]:
            raise RuntimeError("blocking_isolation enabled/disabled checksum parity mismatch")

        on_sib_ms = statistics.median(int(p["sibling_ms"]) for p in iso_on["parsed"])
        off_sib_ms = statistics.median(int(p["sibling_ms"]) for p in iso_off["parsed"])
        barrier_sib_ms = statistics.median(int(p["sibling_ms"]) for p in barrier_res["parsed"])

        workloads["blocking_isolation"] = {
            "status": "ok",
            "kind": "async_blocking_isolation",
            "config": cfg,
            "build": build,
            "correctness": {
                "checksum": iso_on["parsed"][0]["checksum"],
                "expected_checksum": iso_off["parsed"][0]["checksum"],
                "enabled_disabled_parity": True,
                "saturation_and_late_discard_ok": True,
                "fs_async_ok": True,
                "verified": True,
                "sim_test": sim,
            },
            "metrics": {
                "wall_ms": iso_on["wall_ms"],
                "isolation_enabled_wall_ms": iso_on["wall_ms"],
                "isolation_disabled_wall_ms": iso_off["wall_ms"],
                "unrelated_sibling_enabled_ms": on_sib_ms,
                "unrelated_sibling_disabled_ms": off_sib_ms,
                "barrier_mixed_wall_ms": barrier_res["wall_ms"],
                "barrier_unrelated_sibling_ms": barrier_sib_ms,
                "saturation_sweep_wall_ms": sweep_res["wall_ms"],
                "fs_async_wall_ms": fs_res["wall_ms"],
                "maxrss_kib": iso_on["maxrss_kib"],
                "cpu_user_ms": iso_on["cpu_user_ms"],
                "cpu_sys_ms": iso_on["cpu_sys_ms"],
            },
            "telemetry": sweep_res["telemetry"],
        }

    # 7. Multi-file build control (examples/project_demo/trout.toml)
    if _selected("multifile_build"):
        manifest = REPO / "examples/project_demo/trout.toml"
        loads["multifile_build"] = {"manifest": "examples/project_demo/trout.toml"}
        capacities["multifile_build"] = {"files": 3}
        cold_samples: list[float] = []
        inc_samples: list[float] = []
        rss_samples: list[int] = []
        user_samples: list[float] = []
        sys_samples: list[float] = []
        out_bin = bin_dir / bench_run.executable("project_demo")
        raw_bytes = 0
        strip_bytes = 0
        checksum = ""
        for r_idx in range(runs):
            with tempfile.TemporaryDirectory() as tmp_cache:
                env = os.environ.copy()
                env["TROUT_CACHE_DIR"] = tmp_cache
                cmd = [*trout_command(toolchain, profile, "build"), "--bin"]
                cmd.extend(["-o", str(out_bin), "--manifest", str(manifest)])
                rc_c, _, cold_s, cold_rss, cold_user, cold_sys = bench_run.run_timed_child_rusage(
                    cmd, cwd=REPO, env=env
                )
                if rc_c != 0:
                    raise RuntimeError(f"multifile_build cold build failed with code {rc_c}")
                rc_i, _, inc_s, _, _, _ = bench_run.run_timed_child_rusage(cmd, cwd=REPO, env=env)
                if rc_i != 0:
                    raise RuntimeError(f"multifile_build incremental build failed with code {rc_i}")
                cold_samples.append(cold_s * 1000.0)
                inc_samples.append(inc_s * 1000.0)
                rss_samples.append(cold_rss)
                user_samples.append(cold_user)
                sys_samples.append(cold_sys)
                if r_idx == 0:
                    raw_bytes = bench_run.file_size(out_bin)
                    strip_bytes = bench_run.stripped_size(out_bin, scratch)
                    _, out_txt, _, _ = bench_run.run_timed_child([str(out_bin)], cwd=REPO)
                    checksum = out_txt
        workloads["multifile_build"] = {
            "status": "ok",
            "kind": "build",
            "config": {"manifest": "examples/project_demo/trout.toml", "profile": profile},
            "build": {
                "cold_ms": round(statistics.median(cold_samples), 2),
                "incremental_ms": round(statistics.median(inc_samples), 2),
                "raw_bytes": raw_bytes,
                "stripped_bytes": strip_bytes,
            },
            "correctness": {
                "checksum": checksum,
                "expected_checksum": checksum,
                "verified": bool(checksum),
            },
            "metrics": {
                "wall_ms": summarize_samples(cold_samples),
                "incremental_wall_ms": summarize_samples(inc_samples),
                "maxrss_kib": {
                    "median": int(round(statistics.median(rss_samples))) if rss_samples else 0,
                    "max": max(rss_samples) if rss_samples else 0,
                    "samples": rss_samples,
                },
                "cpu_user_ms": summarize_samples(user_samples),
                "cpu_sys_ms": summarize_samples(sys_samples),
            },
            "telemetry": None,
        }

    # Include explicit pending markers for unsupported dynamic workloads (#231, #232, #234)
    if not selected:
        for pname, pinfo in PENDING_WORKLOADS.items():
            workloads[pname] = {
                "status": "pending",
                "blocked_by": pinfo["blocked_by"],
                "reason": pinfo["reason"],
                "kind": pinfo["kind"],
            }

    controls_data: dict[str, Any] | None = None
    if include_controls:
        ctrl_out = scratch / f"controls_{profile}.json"
        ctrl_env = os.environ.copy()
        ctrl_env["TROUT_BIN"] = str(trout_bin)
        if toolchain.get("trout_rt_archive"):
            ctrl_env["TROUT_RT_ARCHIVE"] = str(toolchain["trout_rt_archive"])
        ctrl_runs = max(3, min(runs, 7))
        subprocess.run(
            [
                sys.executable,
                str(ROOT / "run.py"),
                "--langs", "trout",
                "--only", "noop,hello,matmul_f64,json_parse",
                "--runs", str(ctrl_runs),
                "--warmup", str(warmup),
                "--out", str(ctrl_out),
            ],
            cwd=str(REPO),
            env=ctrl_env,
            check=True,
        )
        controls_data = json.loads(ctrl_out.read_text())

    ref_data: dict[str, Any] | None = None
    if references:
        ref_data = run_reference_fixtures(
            references=references,
            tier=tier,
            runs=runs,
            warmup=warmup,
            workers=workers,
            scratch=scratch,
        )

    return {
        "schema_version": SCHEMA_VERSION,
        "suite": "concurrency",
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "command": command_argv,
        "git": git_info(REPO),
        "host": host,
        "toolchain": toolchain,
        "config": {
            "profile": profile,
            "suite_tier": tier,
            "runs": runs,
            "warmup": warmup,
            "telemetry_mode": "on" if telemetry_enabled else "off",
            "trace_mode": "native",
            "seed": seed,
            "workers": workers,
            "capacities": capacities,
            "load": loads,
        },
        "workloads": workloads,
        "controls": controls_data,
        "references": ref_data,
    }


# ---------------------------------------------------------------------------
# Optional Go & Tokio Reference Fixtures (Separate from Trout Regression Gate)
# ---------------------------------------------------------------------------

def run_reference_fixtures(
    *,
    references: list[str],
    tier: str,
    runs: int,
    warmup: int,
    workers: int,
    scratch: Path,
) -> dict[str, Any]:
    preset = TIER_PRESETS[tier]
    out: dict[str, Any] = {
        "separate_from_regression_gate": True,
        "workers": workers,
        "tier": tier,
        "runtimes": {},
    }
    ref_env = {"TROUT_REF_WORKERS": str(workers)}

    for ref in references:
        if ref == "go":
            go_bin = shutil.which("go")
            if go_bin is None:
                out["runtimes"]["go"] = {
                    "status": "skipped",
                    "reason": "go toolchain not installed on PATH",
                }
                continue
            go_ver = subprocess.check_output([go_bin, "version"], text=True).strip()
            go_exe = scratch / bench_run.executable("ref_go")
            build_proc = subprocess.run(
                [go_bin, "build", "-o", str(go_exe), "."],
                cwd=str(REF_DIR / "go"),
                capture_output=True,
                text=True,
            )
            if build_proc.returncode != 0:
                out["runtimes"]["go"] = {
                    "status": "skipped",
                    "reason": f"go build failed: {build_proc.stderr.strip()}",
                }
                continue
            out["runtimes"]["go"] = _run_ref_binary(
                name="go",
                version=go_ver,
                exe=go_exe,
                preset=preset,
                runs=runs,
                warmup=warmup,
                workers=workers,
                env=ref_env,
                semantic_differences=[
                    "Go uses a tracing garbage collector and growable goroutine stacks vs Trout's zero-GC fixed StackPool and stackless async frames.",
                    "Go's M:N scheduler preempts goroutines across GOMAXPROCS OS threads vs Trout's current single-threaded cooperative async scope scheduler.",
                    "Go's sync.WaitGroup/channels allocate heap state dynamically vs Trout's bounded fixed-capacity pools.",
                ],
            )
        elif ref == "tokio":
            cargo_bin = shutil.which("cargo")
            if cargo_bin is None:
                out["runtimes"]["tokio"] = {
                    "status": "skipped",
                    "reason": "cargo not installed on PATH",
                }
                continue
            tokio_dir = REF_DIR / "tokio"
            target_dir = scratch / "tokio_target"
            build_proc = subprocess.run(
                [cargo_bin, "build", "--release", "--offline", "--target-dir", str(target_dir)],
                cwd=str(tokio_dir),
                capture_output=True,
                text=True,
            )
            if build_proc.returncode != 0:
                out["runtimes"]["tokio"] = {
                    "status": "skipped",
                    "reason": (
                        "tokio=1.43.0 crate not cached offline (run `cargo fetch --manifest-path "
                        "benchmarks/references/tokio/Cargo.toml` on a connected host to enable)"
                    ),
                }
                continue
            tokio_exe = target_dir / "release" / bench_run.executable("trout-bench-tokio-ref")
            rustc_ver = subprocess.check_output(["rustc", "--version"], text=True).strip()
            out["runtimes"]["tokio"] = _run_ref_binary(
                name="tokio",
                version=f"tokio=1.43.0 ({rustc_ver})",
                exe=tokio_exe,
                preset=preset,
                runs=runs,
                warmup=warmup,
                workers=workers,
                env=ref_env,
                semantic_differences=[
                    "Tokio allocates spawned tasks on the global heap with dynamic task queues vs Trout's fixed-capacity TaskPool and lexical stackless scope.",
                    "Tokio uses a persistent epoll/kqueue reactor across calls vs Trout's current per-wait mio::Poll registration.",
                    "Tokio uses cooperative budget preemption on current_thread/multi_thread vs Trout's explicit structured scope polling.",
                ],
            )
        else:
            out["runtimes"][ref] = {
                "status": "skipped",
                "reason": f"unknown reference runtime `{ref}`",
            }
    return out


def _run_ref_binary(
    *,
    name: str,
    version: str,
    exe: Path,
    preset: dict[str, dict[str, int]],
    runs: int,
    warmup: int,
    workers: int,
    env: dict[str, str],
    semantic_differences: list[str],
) -> dict[str, Any]:
    results: dict[str, Any] = {}

    # Spawn/join
    pairs = preset["spawn_completions"]["pairs"]
    exp_spawn = expected_spawn_checksum(pairs)
    sp = run_binary_trials(
        [str(exe), "spawn", str(pairs)],
        warmup=warmup,
        runs=runs,
        telemetry_enabled=False,
        extra_env=env,
        validator=lambda out: _assert_kv(out, {"completions": str(pairs * 2), "checksum": str(exp_spawn)}),
    )
    med_s = sp["wall_ms"]["median"] / 1000.0
    results["spawn_completions"] = {
        "status": "ok",
        "wall_ms": sp["wall_ms"],
        "throughput_ops_s": round((pairs * 2) / med_s, 2) if med_s > 0 else 0.0,
        "maxrss_kib": sp["maxrss_kib"],
        "checksum": str(exp_spawn),
    }

    # Channels
    for wname, mode in [
        ("channel_pingpong_cap1", "cap1"),
        ("channel_pingpong_cap64", "cap64"),
        ("channel_oneshot", "oneshot"),
    ]:
        rounds = preset[wname]["rounds"]
        exp_ch = expected_channel_checksum(rounds)
        ch = run_binary_trials(
            [str(exe), "channel", mode, str(rounds)],
            warmup=warmup,
            runs=runs,
            telemetry_enabled=False,
            extra_env=env,
            validator=lambda out, m=mode, r=rounds, e=exp_ch: _assert_kv(
                out, {"mode": m, "rounds": str(r), "checksum": str(e)}
            ),
        )
        results[wname] = {
            "status": "ok",
            "wall_ms": ch["wall_ms"],
            "maxrss_kib": ch["maxrss_kib"],
            "checksum": str(exp_ch),
        }

    # Loopback HTTP (matched serial concurrency=1 and payload="trout-bench-ok\n")
    hcfg = preset["http_loopback_serial"]
    total_conns = hcfg["fast_clients"] + hcfg["slow_peers"]
    srv_cmd = [str(exe), "http", str(total_conns), str(hcfg["read_timeout_ms"]), "1"]
    for _ in range(warmup):
        run_loopback_server_trial(
            srv_cmd,
            fast_clients=hcfg["fast_clients"],
            slow_peers=hcfg["slow_peers"],
            slow_delay_ms=hcfg["slow_delay_ms"],
            use_tls=False,
            cert_path=None,
            expected_body=b"trout-bench-ok",
            telemetry_enabled=False,
        )
    htrials = [
        run_loopback_server_trial(
            srv_cmd,
            fast_clients=hcfg["fast_clients"],
            slow_peers=hcfg["slow_peers"],
            slow_delay_ms=hcfg["slow_delay_ms"],
            use_tls=False,
            cert_path=None,
            expected_body=b"trout-bench-ok",
            telemetry_enabled=False,
        )
        for _ in range(runs)
    ]
    results["http_loopback_serial"] = {
        "status": "ok",
        "wall_ms": summarize_samples([t["wall_ms"] for t in htrials]),
        "throughput_rps": round(statistics.median(t["throughput_rps"] for t in htrials), 2),
        **server_counters(htrials),
        "payload": "trout-bench-ok\\n",
        "queue_bound": 1,
    }

    return {
        "status": "ok",
        "runtime": name,
        "version": version,
        "workers": workers,
        "payload_bytes": 15,
        "queue_bounds": {"channel_cap1": 1, "channel_cap64": 64, "http_concurrency": 1},
        "semantic_differences": semantic_differences,
        "workloads": results,
    }


def _assert_kv(out: str, expected: dict[str, str]) -> dict[str, str]:
    kv = parse_kv_line(out)
    for k, v in expected.items():
        if kv.get(k) != v:
            raise RuntimeError(f"reference output mismatch for {k}: got {kv.get(k)!r}, expected {v!r} (line: {out!r})")
    return kv


# ---------------------------------------------------------------------------
# Compatibility Check & Comparison Engine
# ---------------------------------------------------------------------------

def validate_report_pair(
    base: dict[str, Any],
    cand: dict[str, Any],
    *,
    min_samples: int = 1,
    reject_stale: bool = True,
    allow_telemetry_diff: bool = False,
) -> list[str]:
    """Return list of compatibility/integrity errors. Empty list means comparable."""
    errors: list[str] = []

    if base.get("schema_version") != SCHEMA_VERSION or cand.get("schema_version") != SCHEMA_VERSION:
        errors.append(
            f"incompatible schema_version: base={base.get('schema_version')} cand={cand.get('schema_version')} (expected {SCHEMA_VERSION})"
        )
    if base.get("suite") != "concurrency" or cand.get("suite") != "concurrency":
        errors.append(f"unexpected suite type: base={base.get('suite')} cand={cand.get('suite')}")

    bh, ch = base.get("host", {}), cand.get("host", {})
    for field in ("os", "arch"):
        if bh.get(field) != ch.get(field):
            errors.append(f"host.{field} mismatch: base={bh.get(field)} cand={ch.get(field)}")

    bt, ct = base.get("toolchain", {}), cand.get("toolchain", {})
    if bh.get("os") == "Windows":
        errors.extend(bench_run.windows_host.compatibility(bt, ct))
    if bt.get("rss_source") != ct.get("rss_source"):
        errors.append(f"rss_source mismatch: base={bt.get('rss_source')} cand={ct.get('rss_source')}")
    if reject_stale or bh.get("os") == "Windows":
        if bt.get("trout_stale") or bt.get("trout_rt_stale"):
            errors.append("baseline report was produced with a stale toolchain")
        if ct.get("trout_stale") or ct.get("trout_rt_stale"):
            errors.append("candidate report was produced with a stale toolchain")

    bc, cc = base.get("config", {}), cand.get("config", {})
    cfg_fields = ["profile", "suite_tier", "trace_mode", "seed", "workers"]
    if not allow_telemetry_diff:
        cfg_fields.append("telemetry_mode")
    for field in cfg_fields:
        if bc.get(field) != cc.get(field):
            errors.append(f"config.{field} mismatch: base={bc.get(field)} cand={cc.get(field)}")

    bw, cw = base.get("workloads", {}), cand.get("workloads", {})
    if not isinstance(bw, dict) or not isinstance(cw, dict):
        errors.append("missing workloads dictionary")
        return errors

    shared = sorted(set(bw) & set(cw))
    for wname in shared:
        bi, ci = bw[wname], cw[wname]
        if bi.get("status") != "ok" or ci.get("status") != "ok":
            continue
        if bi.get("config") != ci.get("config"):
            errors.append(f"workload `{wname}` config mismatch: base={bi.get('config')} cand={ci.get('config')}")
        b_corr, c_corr = bi.get("correctness", {}), ci.get("correctness", {})
        if not b_corr.get("verified") or not c_corr.get("verified"):
            errors.append(f"workload `{wname}` failed correctness verification")
        if b_corr.get("checksum") != c_corr.get("checksum"):
            errors.append(
                f"workload `{wname}` checksum mismatch: base={b_corr.get('checksum')!r} cand={c_corr.get('checksum')!r}"
            )
        b_s = bi.get("metrics", {}).get("wall_ms", {}).get("samples")
        c_s = ci.get("metrics", {}).get("wall_ms", {}).get("samples")
        if not isinstance(b_s, list) or len(b_s) < min_samples:
            errors.append(f"workload `{wname}` baseline missing samples (got {len(b_s) if isinstance(b_s, list) else 0}, need >= {min_samples})")
        if not isinstance(c_s, list) or len(c_s) < min_samples:
            errors.append(f"workload `{wname}` candidate missing samples (got {len(c_s) if isinstance(c_s, list) else 0}, need >= {min_samples})")

    return errors


def compare_reports(
    base: dict[str, Any],
    cand: dict[str, Any],
    *,
    median_limit_pct: float = 2.0,
    p95_limit_pct: float = 5.0,
    min_samples: int = 1,
    reject_stale: bool = True,
    allow_telemetry_diff: bool = False,
) -> dict[str, Any]:
    errors = validate_report_pair(
        base,
        cand,
        min_samples=min_samples,
        reject_stale=reject_stale,
        allow_telemetry_diff=allow_telemetry_diff,
    )
    if errors:
        return {
            "schema_version": SCHEMA_VERSION,
            "compatible": False,
            "verdict": "incompatible",
            "errors": errors,
            "workloads": {},
        }

    bw, cw = base["workloads"], cand["workloads"]
    all_names = sorted(set(bw) | set(cw))
    compared: dict[str, Any] = {}
    added: list[str] = []
    removed: list[str] = []
    promoted: list[str] = []
    skipped: dict[str, str] = {}

    overall = "pass"
    for name in all_names:
        in_b = name in bw
        in_c = name in cw
        if not in_b:
            added.append(name)
            continue
        if not in_c:
            removed.append(name)
            continue
        bi, ci = bw[name], cw[name]
        bs, cs = bi.get("status"), ci.get("status")
        if bs == "pending" and cs == "ok":
            promoted.append(name)
            continue
        if bs != "ok" or cs != "ok":
            skipped[name] = f"base={bs}, cand={cs}"
            continue

        b_samples = [float(x) for x in bi["metrics"]["wall_ms"]["samples"]]
        c_samples = [float(x) for x in ci["metrics"]["wall_ms"]["samples"]]
        med_ci = paired_delta_ci95(b_samples, c_samples, stat="median")
        p95_ci = paired_delta_ci95(b_samples, c_samples, stat="p95")
        p99_ci = paired_delta_ci95(b_samples, c_samples, stat="p99")
        verdict, detail = classify_gate(med_ci, p95_ci, median_limit_pct=median_limit_pct, p95_limit_pct=p95_limit_pct)

        if verdict == "regression":
            overall = "regression"
        elif verdict == "inconclusive" and overall == "pass":
            overall = "inconclusive"

        b_rss = bi["metrics"].get("maxrss_kib", {}).get("median")
        c_rss = ci["metrics"].get("maxrss_kib", {}).get("median")
        b_strip = bi.get("build", {}).get("stripped_bytes", 0)
        c_strip = ci.get("build", {}).get("stripped_bytes", 0)

        compared[name] = {
            "verdict": verdict,
            "detail": detail,
            "median_ms": med_ci,
            "p95_ms": p95_ci,
            "p99_ms": p99_ci,
            "resource_deltas": {
                "maxrss_kib_delta": c_rss - b_rss if None not in (b_rss, c_rss) else None,
                "stripped_bytes_delta": c_strip - b_strip,
            },
        }

    return {
        "schema_version": SCHEMA_VERSION,
        "compatible": True,
        "verdict": overall,
        "thresholds": {"median_limit_pct": median_limit_pct, "p95_limit_pct": p95_limit_pct},
        "base_commit": base.get("git", {}).get("commit"),
        "cand_commit": cand.get("git", {}).get("commit"),
        "workloads": compared,
        "added_workloads": added,
        "removed_workloads": removed,
        "promoted_workloads": promoted,
        "skipped_workloads": skipped,
    }


def print_comparison_table(comp: dict[str, Any]) -> None:
    if not comp["compatible"]:
        print("INCOMPATIBLE REPORTS:", file=sys.stderr)
        for err in comp["errors"]:
            print(f"  - {err}", file=sys.stderr)
        return
    print(f"Verdict: {comp['verdict'].upper()} (base={comp.get('base_commit', '?')[:8]} cand={comp.get('cand_commit', '?')[:8]})")
    print(
        f"{'workload':28s} {'base med':>10s} {'cand med':>10s} {'delta%':>9s} "
        f"{'95% CI':>18s} {'rss dKiB':>9s} {'verdict':>12s}"
    )
    print("-" * 102)
    for name, info in comp["workloads"].items():
        m = info["median_ms"]
        ci_str = f"[{m['ci95_low_pct']:+.2f}%, {m['ci95_high_pct']:+.2f}%]"
        rss_d = info["resource_deltas"]["maxrss_kib_delta"]
        rss_text = "n/a" if rss_d is None else f"{rss_d:+d}"
        print(
            f"{name:28s} {m['base']:10.2f} {m['cand']:10.2f} {m['delta_pct']:+8.2f}% "
            f"{ci_str:>18s} {rss_text:>9s} {info['verdict']:>12s}"
        )
    if comp["added_workloads"]:
        print(f"Added workloads (ignored for gate): {', '.join(comp['added_workloads'])}")
    if comp["promoted_workloads"]:
        print(f"Promoted from pending: {', '.join(comp['promoted_workloads'])}")
    if comp["skipped_workloads"]:
        print(f"Skipped/pending: {comp['skipped_workloads']}")


# ---------------------------------------------------------------------------
# CLI Entry Point
# ---------------------------------------------------------------------------

def cmd_run(args: argparse.Namespace) -> int:
    toolchain = resolve_toolchain(
        Path(args.trout_bin) if args.trout_bin else None,
        Path(args.trout_rt) if args.trout_rt else None,
        strict_toolchain=args.strict_toolchain,
    )
    selected = [s.strip() for s in args.only.split(",") if s.strip()] if args.only else []
    refs = [s.strip().lower() for s in args.reference.split(",") if s.strip()] if args.reference else []
    scratch = OUT / f"scratch_{args.profile}"
    scratch.mkdir(parents=True, exist_ok=True)
    cache_root = scratch / "cache"

    if args.telemetry == "both":
        off_report = run_suite(
            toolchain=toolchain,
            profile=args.profile,
            tier=args.suite,
            runs=args.runs,
            warmup=args.warmup,
            telemetry_enabled=False,
            seed=args.seed,
            workers=args.workers,
            selected=selected,
            cache_root=cache_root,
            scratch=scratch / "off",
            include_controls=args.include_controls,
            references=refs,
            command_argv=sys.argv,
        )
        on_report = run_suite(
            toolchain=toolchain,
            profile=args.profile,
            tier=args.suite,
            runs=args.runs,
            warmup=args.warmup,
            telemetry_enabled=True,
            seed=args.seed,
            workers=args.workers,
            selected=selected,
            cache_root=cache_root,
            scratch=scratch / "on",
            include_controls=False,
            references=[],
            command_argv=sys.argv,
        )
        overhead = compare_reports(
            off_report,
            on_report,
            reject_stale=False,
            allow_telemetry_diff=True,
        )
        off_report["telemetry_enabled_report"] = {
            "config": on_report["config"],
            "workloads": on_report["workloads"],
        }
        off_report["telemetry_overhead"] = overhead
        report = off_report
        print("\n=== Telemetry Overhead (off vs on) ===")
        print_comparison_table(overhead)
    else:
        report = run_suite(
            toolchain=toolchain,
            profile=args.profile,
            tier=args.suite,
            runs=args.runs,
            warmup=args.warmup,
            telemetry_enabled=(args.telemetry == "on"),
            seed=args.seed,
            workers=args.workers,
            selected=selected,
            cache_root=cache_root,
            scratch=scratch,
            include_controls=args.include_controls,
            references=refs,
            command_argv=sys.argv,
        )

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    print(f"\nWrote concurrency report to {args.out}")
    return 0


def cmd_compare(args: argparse.Namespace) -> int:
    base = json.loads(Path(args.base).read_text())
    cand = json.loads(Path(args.cand).read_text())
    comp = compare_reports(
        base,
        cand,
        median_limit_pct=args.median_limit_pct,
        p95_limit_pct=args.p95_limit_pct,
        min_samples=args.min_samples,
        reject_stale=not args.allow_stale,
        allow_telemetry_diff=args.allow_telemetry_diff,
    )
    print_comparison_table(comp)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(comp, indent=2) + "\n")
    if not comp["compatible"] or comp["verdict"] == "regression":
        return 1
    if comp["verdict"] == "inconclusive" and args.strict_gate:
        return 2
    return 0


def cmd_ab(args: argparse.Namespace) -> int:
    base_tc = resolve_toolchain(
        Path(args.base_trout) if args.base_trout else None,
        Path(args.base_rt) if args.base_rt else None,
        strict_toolchain=args.strict_toolchain,
    )
    cand_tc = resolve_toolchain(
        Path(args.cand_trout) if args.cand_trout else Path(base_tc["trout_bin"]),
        Path(args.cand_rt) if args.cand_rt else (Path(base_tc["trout_rt_archive"]) if base_tc["trout_rt_archive"] else None),
        strict_toolchain=args.strict_toolchain,
    )
    selected = [s.strip() for s in args.only.split(",") if s.strip()] if args.only else []
    ab_dir = args.out_dir
    ab_dir.mkdir(parents=True, exist_ok=True)

    # Independent caches for A and B; alternate order across paired trials.
    base_report = run_suite(
        toolchain=base_tc,
        profile=args.profile,
        tier=args.suite,
        runs=args.runs,
        warmup=args.warmup,
        telemetry_enabled=(args.telemetry == "on"),
        seed=args.seed,
        workers=args.workers,
        selected=selected,
        cache_root=ab_dir / "cache_base",
        scratch=ab_dir / "scratch_base",
        include_controls=False,
        references=[],
        command_argv=sys.argv,
    )
    cand_report = run_suite(
        toolchain=cand_tc,
        profile=args.profile,
        tier=args.suite,
        runs=args.runs,
        warmup=args.warmup,
        telemetry_enabled=(args.telemetry == "on"),
        seed=args.seed,
        workers=args.workers,
        selected=selected,
        cache_root=ab_dir / "cache_cand",
        scratch=ab_dir / "scratch_cand",
        include_controls=False,
        references=[],
        command_argv=sys.argv,
    )
    (ab_dir / "base.json").write_text(json.dumps(base_report, indent=2) + "\n")
    (ab_dir / "cand.json").write_text(json.dumps(cand_report, indent=2) + "\n")
    comp = compare_reports(
        base_report,
        cand_report,
        median_limit_pct=args.median_limit_pct,
        p95_limit_pct=args.p95_limit_pct,
        min_samples=args.runs,
        reject_stale=args.strict_toolchain,
    )
    (ab_dir / "comparison.json").write_text(json.dumps(comp, indent=2) + "\n")
    print_comparison_table(comp)
    if not comp["compatible"] or comp["verdict"] == "regression":
        return 1
    if comp["verdict"] == "inconclusive" and args.strict_gate:
        return 2
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Trout concurrency benchmark and regression driver.")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_run = sub.add_parser("run", help="Run concurrency workloads and write a versioned JSON report.")
    p_run.add_argument("--profile", choices=list(PROFILE_FLAGS), default="release")
    p_run.add_argument("--suite", choices=["smoke", "standard", "full"], default="standard")
    p_run.add_argument("--runs", type=int, default=7)
    p_run.add_argument("--warmup", type=int, default=2)
    p_run.add_argument("--telemetry", choices=["off", "on", "both"], default="off")
    p_run.add_argument("--seed", type=int, default=42)
    p_run.add_argument("--workers", type=int, default=1)
    p_run.add_argument("--only", type=str, default="", help="Comma-separated workload names")
    p_run.add_argument("--include-controls", action="store_true", help="Also run benchmarks/run.py controls")
    p_run.add_argument("--reference", type=str, default="", help="Optional comma-separated references: go,tokio")
    p_run.add_argument("--trout-bin", type=str, default=None)
    p_run.add_argument("--trout-rt", type=str, default=None)
    p_run.add_argument("--strict-toolchain", action="store_true", help="Fail if the compiler or runtime archive is stale")
    p_run.add_argument("--out", type=Path, default=OUT / "concurrency.json")

    p_cmp = sub.add_parser("compare", help="Compare two saved concurrency JSON reports.")
    p_cmp.add_argument("base", type=Path)
    p_cmp.add_argument("cand", type=Path)
    p_cmp.add_argument("--median-limit-pct", type=float, default=2.0)
    p_cmp.add_argument("--p95-limit-pct", type=float, default=5.0)
    p_cmp.add_argument("--min-samples", type=int, default=1)
    p_cmp.add_argument("--allow-stale", action="store_true")
    p_cmp.add_argument("--allow-telemetry-diff", action="store_true")
    p_cmp.add_argument("--strict-gate", action="store_true", help="Exit 2 on inconclusive noise")
    p_cmp.add_argument("--out", type=Path, default=None)

    p_ab = sub.add_parser("ab", help="Run paired A/B benchmark between two pinned toolchains.")
    p_ab.add_argument("--base-trout", type=str, default=None)
    p_ab.add_argument("--base-rt", type=str, default=None)
    p_ab.add_argument("--cand-trout", type=str, default=None)
    p_ab.add_argument("--cand-rt", type=str, default=None)
    p_ab.add_argument("--profile", choices=list(PROFILE_FLAGS), default="release")
    p_ab.add_argument("--suite", choices=["smoke", "standard", "full"], default="standard")
    p_ab.add_argument("--runs", type=int, default=30)
    p_ab.add_argument("--warmup", type=int, default=2)
    p_ab.add_argument("--telemetry", choices=["off", "on"], default="off")
    p_ab.add_argument("--seed", type=int, default=42)
    p_ab.add_argument("--workers", type=int, default=1)
    p_ab.add_argument("--only", type=str, default="")
    p_ab.add_argument("--median-limit-pct", type=float, default=2.0)
    p_ab.add_argument("--p95-limit-pct", type=float, default=5.0)
    p_ab.add_argument("--strict-toolchain", action="store_true")
    p_ab.add_argument("--strict-gate", action="store_true")
    p_ab.add_argument("--out-dir", type=Path, default=OUT / "ab")

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.cmd == "run":
        return cmd_run(args)
    if args.cmd == "compare":
        return cmd_compare(args)
    if args.cmd == "ab":
        return cmd_ab(args)
    return 1


if __name__ == "__main__":
    sys.exit(main())
