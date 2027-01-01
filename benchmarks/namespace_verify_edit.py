#!/usr/bin/env python3
"""Compare fresh strict verification after the same leaf-body edit and cache restore."""
import argparse
import itertools
import json
import os
import random
import shutil
import tempfile
from pathlib import Path

import namespace_bench as bench


def capture(roots, rounds):
    lanes = {name: bench.toolchain(root, "release") for name, root in roots.items()}
    for field in ("rt", "std", "lock"):
        bench.expect(len({lane[2][field] for lane in lanes.values()}) == 1,
                     f"mismatched {field} across checkouts")
    original, _ = bench.workflow()
    edited, _ = bench.workflow("body")
    inputs = [path for path in original if path != "main.spec.tr"]
    args = ["verify", "--strict", "--json", "--cache-dir", "proofs", *inputs]
    orders = list(itertools.permutations(lanes))
    random.Random(bench.SEED).shuffle(orders)
    samples = []

    def verify(lane, directory):
        binary, env, _ = lanes[lane]
        stdout, metrics = bench.sample([binary, *args], directory, env)
        result = json.loads(stdout)
        bench.check_proof(result)
        bench.expect((result["disk_proof_hits"], result["disk_proof_writes"]) == (0, 5),
                     "unexpected proof cache outcome")
        return metrics

    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        bench.write_sources(directory, original)
        verify(next(iter(lanes)), directory)
        seed_cache = directory / "primed"
        cache = directory / "proofs"
        cache.rename(seed_cache)
        bench.write_sources(directory, edited)
        for trial in range(-2, rounds):
            order = orders[trial % len(orders)]
            row = {}
            for lane in order:
                shutil.copytree(seed_cache, cache)
                row[lane] = verify(lane, directory)
                shutil.rmtree(cache)
            if trial >= 0:
                samples.append(row)

    candidate = next(reversed(lanes))
    comparisons = {}
    for reference in lanes:
        if reference != candidate:
            comparisons[reference] = {
                stat: bench.concurrency.paired_delta_ci95(
                    [row[reference]["wall_ms"] for row in samples],
                    [row[candidate]["wall_ms"] for row in samples], stat=stat)
                for stat in ("median", "p95")
            }
    affinity = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None
    return dict(host=bench.concurrency.host_info(), cpu_affinity=affinity, lanes={k: v[2] for k, v in lanes.items()},
                args=args, warmups=2, rounds=rounds, order_cycle=orders, candidate=candidate,
                original_sha256=bench.digest(original), edited_sha256=bench.digest(edited),
                expected_disk_hits=0, expected_disk_writes=5, samples=samples, comparisons=comparisons)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", nargs=2, action="append", required=True, metavar=("LABEL", "CHECKOUT"),
                        help="two or three uniquely labelled checkouts, candidate last")
    parser.add_argument("--rounds", type=int, default=600)
    parser.add_argument("--out", required=True, type=Path)
    opts = parser.parse_args()
    roots = {label: Path(root) for label, root in opts.root}
    if len(roots) not in (2, 3) or len(roots) != len(opts.root) or opts.rounds < 1:
        parser.error("provide two or three distinct labels and a positive round count")
    report = capture(roots, opts.rounds)
    opts.out.parent.mkdir(parents=True, exist_ok=True)
    opts.out.write_text(json.dumps(report, separators=(",", ":")) + "\n")
    print(json.dumps(report["comparisons"], indent=2))
