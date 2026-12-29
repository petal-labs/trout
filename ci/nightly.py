"""Replay randomized simulations or record the native compile/runtime benchmark."""
import argparse
import json
from pathlib import Path
import random
import subprocess

import sys

ROOT = Path(__file__).resolve().parents[1]
TROUT = ROOT / "target/release/trout"
TROUT_RT = ROOT / "target/runtime/libtrout_rt.a"
COMPILE_BUDGET_US = 100_000


def soak(start):
    rng = random.Random(start)
    for _ in range(128):
        seed = rng.getrandbits(64)
        cmd = [TROUT, "sim", "--seed", str(seed), "--json"]
        first = subprocess.check_output(cmd)
        replay = subprocess.check_output(cmd)
        report = json.loads(first)
        trace = report["trace"]
        if (first != replay or report["deterministic"] is not True or trace["seed"] != seed
                or trace["leaked_handles"] != 0 or trace["reclaim_after_ack"] is not True):
            raise SystemExit(f"sim invariant failed for seed {seed}: {first!r}")
    print(f"128 simulations and byte-identical replays passed (seed stream {start})")


def benchmark(output):
    cmd = [TROUT, "bench", "--iters", "9", "--json", ROOT / "examples/runnable/bench_matrix_pool.tr"]
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, check=False)
    output.write_bytes(proc.stdout)
    proc.check_returncode()
    report = json.loads(proc.stdout)
    print(json.dumps(report, indent=2))
    if report["parity_ok"] is not True or not 0 < report["cranelift_p50_us"] < COMPILE_BUDGET_US:
        raise SystemExit("runtime parity or Cranelift p50 compile budget failed")


def concurrency(output, suite, runs):
    cmd = [
        sys.executable,
        str(ROOT / "benchmarks/concurrency.py"),
        "run",
        "--profile", "release",
        "--suite", suite,
        "--runs", str(runs),
        "--warmup", "2",
        "--telemetry", "both",
        "--trout-bin", str(TROUT),
        "--out", str(output),
    ]
    if TROUT_RT.is_file():
        cmd.extend(["--trout-rt", str(TROUT_RT)])
    subprocess.run(cmd, cwd=ROOT, check=True)
    report = json.loads(output.read_text())
    if report.get("schema_version") != 1:
        raise SystemExit(f"unexpected concurrency schema_version: {report.get('schema_version')}")
    for name, info in report.get("workloads", {}).items():
        status = info.get("status")
        if status == "ok":
            if not info.get("correctness", {}).get("verified"):
                raise SystemExit(f"concurrency workload {name} failed correctness verification")
        elif status == "skipped":
            if not info.get("reason"):
                raise SystemExit(f"skipped concurrency workload {name} missing explicit reason")
        elif status != "pending":
            raise SystemExit(f"unexpected status {status!r} for workload {name}")
    print(f"concurrency nightly report written to {output} ({len(report['workloads'])} entries)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("soak").add_argument("seed", type=int)
    sub.add_parser("bench").add_argument("output", type=Path)
    p_conc = sub.add_parser("concurrency")
    p_conc.add_argument("output", type=Path)
    p_conc.add_argument("--suite", choices=["smoke", "standard", "full"], default="standard")
    p_conc.add_argument("--runs", type=int, default=7)
    args = parser.parse_args()
    if args.cmd == "soak":
        soak(args.seed)
    elif args.cmd == "bench":
        benchmark(args.output)
    else:
        concurrency(args.output, args.suite, args.runs)
