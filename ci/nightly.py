"""Replay randomized simulations or record the native compile/runtime benchmark."""
import argparse
import json
from pathlib import Path
import random
import subprocess

ROOT = Path(__file__).resolve().parents[1]
TROUT = ROOT / "target/release/trout"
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


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("soak").add_argument("seed", type=int)
    sub.add_parser("bench").add_argument("output", type=Path)
    args = parser.parse_args()
    if args.cmd == "soak":
        soak(args.seed)
    else:
        benchmark(args.output)
