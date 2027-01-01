#!/usr/bin/env python3
"""Time plain check and measure its load and semantic phases in an instrumented CLI."""
import argparse
import itertools
import json
import os
import random
import tempfile
from pathlib import Path

import namespace_bench as bench


def measure_lane(cli, timed, env, directory, inputs):
    if timed is None:
        output, plain = bench.sample([cli, "check", *inputs], directory, env)
        bench.expect(output.strip() == "check passed: 0 diagnostics", "unexpected check output")
        output, machine = bench.sample([cli, "check", "--json", *inputs], directory, env)
        bench.expect(json.loads(output) == [], "unexpected check diagnostics")
        return dict(plain_ms=plain["wall_ms"], json_ms=machine["wall_ms"])

    args = ["check", "--json", *inputs]
    output, metrics = bench.sample([cli, *args], directory, env)
    bench.expect(json.loads(output) == [], "unexpected check diagnostics")
    version, startup = bench.sample([cli, "--version"], directory, env)
    measured = bench.describe_bench.measure_command([str(timed), *args], cwd=directory, env=env)
    bench.expect(measured["returncode"] == 0 and json.loads(measured["stdout"]) == [],
                 "instrumented check failed")
    marker, load, semantic = measured["stderr"].strip().split()
    bench.expect(marker == "check-phases" and version.strip(), "missing phase markers")
    load_ms, semantic_ms = int(load) / 1e6, int(semantic) / 1e6
    return dict(check_ms=metrics["wall_ms"], version_ms=startup["wall_ms"], load_ms=load_ms,
                semantic_ms=semantic_ms, instrumented_ms=measured["wall_ms"],
                outside_phases_ms=measured["wall_ms"] - load_ms - semantic_ms)


def capture(roots, rounds, wall_only=False):
    orders = list(itertools.permutations(roots))
    random.Random(bench.SEED).shuffle(orders)
    files, _ = bench.workflow("body")
    inputs = [p for p in files if p != "test.tr"]
    lanes, commands = {}, {}
    for name, root in roots.items():
        cli, env, meta = bench.toolchain(root, "release")
        timed = None
        lanes[name] = meta
        if not wall_only:
            timed = cli.with_name("trout-check-timed" + cli.suffix)
            bench.expect(bench.command_version([timed, "--version"]) == meta["version"],
                         f"{name}: instrumented compiler revision mismatch")
            lanes[name] = dict(meta, instrumented=bench.run.sha256_file(timed))
        commands[name] = (cli, timed, env)
    for field in ("std", "rt", "lock"):
        bench.expect(len({v[field] for v in lanes.values()}) == 1, f"mismatched {field}")
    trials = []
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        bench.write_sources(directory, files)
        for i in range(-2, rounds):
            row = {name: measure_lane(*commands[name], directory, inputs)
                   for name in orders[i % len(orders)]}
            if i >= 0:
                trials.append(row)
    candidate = next(reversed(roots))
    comparisons = {}
    for ref, other in itertools.combinations(roots, 2):
        metrics = {}
        for metric in trials[0][other]:
            baseline = [row[ref][metric] for row in trials]
            samples = [row[other][metric] for row in trials]
            metrics[metric] = {
                stat: bench.concurrency.paired_delta_ci95(baseline, samples, stat=stat)
                for stat in ("median", "p95")
            }
        comparisons[f"{ref}-to-{other}"] = metrics
    patch = Path(__file__).with_name("namespace-check-timing.patch")
    return dict(lanes=lanes, candidate=candidate, host=bench.concurrency.host_info(),
                affinity=sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None,
                instrumentation_sha256=None if wall_only else bench.run.sha256_file(patch), inputs=inputs,
                input_sha256=bench.digest(files), rounds=rounds, warmups=2,
                order_cycle=orders, trials=trials, comparisons=comparisons)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", nargs=2, action="append", required=True, metavar=("LABEL", "CHECKOUT"))
    parser.add_argument("--rounds", type=int, default=600)
    parser.add_argument("--wall-only", action="store_true",
                        help="compare plain and JSON check in the original release executables")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    roots = {name: Path(path) for name, path in args.root}
    if len(roots) not in (2, 3) or len(roots) != len(args.root) or args.rounds < 1:
        parser.error("specify two or three distinct lanes, candidate last, and a positive round count")
    report = capture(roots, args.rounds, args.wall_only)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, separators=(",", ":")) + "\n")
    print(json.dumps(report["comparisons"], indent=2))
