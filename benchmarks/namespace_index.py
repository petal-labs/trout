#!/usr/bin/env python3
"""Index construction/lookup and existing package binder on 10,000 declarations."""
import argparse
import json
import os
import random
import re
import subprocess
import tempfile
from pathlib import Path

from namespace_bench import concurrency, describe_bench, digest, expect, namespaces, run, write_sources


def allocations(cmd, cwd, profiler):
    env = {**os.environ, "LD_PRELOAD": str(profiler)}
    p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, check=True)
    plain = re.sub(r"\x1b\[[0-9;]*m", "", p.stderr)
    calls = re.findall(r"^\s*(?:realloc|malloc|calloc)\|\s+(\d+)", plain, re.M)
    expect(len(calls) == 3, "missing glibc allocation counters")
    return sum(map(int, calls))


def capture(binary, pairs, modules, depth, profiler):
    report = dict(version=1, host=concurrency.host_info(), rss_source=run.rss_source(), seed=391,
                  modules=modules, depth=depth, binary_sha256=run.sha256_file(binary), cases={})
    if profiler is None:
        report["allocation_status"] = "unsupported: no glibc memusage profiler selected"
    for layout in ("unique", "nested"):
        _, _, files, _, _ = next(namespaces.fanout(modules, depth, 391, [layout]))
        case = report["cases"][layout] = dict(input_sha256=digest(files), samples=[])
        for i in range(pairs + 2):
            with tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp)
                write_sources(directory, files)
                paths = sorted(files)
                random.Random(391 + i).shuffle(paths)
                (directory / "files").write_text("\n".join(paths) + "\n")
                modes = ["binder", "index"] if layout == "unique" else ["index"]
                if i % 2:
                    modes.reverse()
                sample = {}
                for mode in modes:
                    result = describe_bench.measure_command([str(binary), mode, "files"], cwd=directory)
                    expect(result["returncode"] == 0, result["stderr"])
                    fields = result["stdout"].split()
                    sample[mode] = dict(build_ns=int(fields[0]), process_rss_kib=result["maxrss_kib"])
                    if mode == "index":
                        count = modules * 10 + 1
                        expect(int(fields[2]) == count, "wrong index cardinality")
                        expect(case.setdefault("identity_sha256", fields[3]) == fields[3], "unstable identities")
                        sample[mode].update(lookup_ns=int(fields[1]), lookups_per_second=count * 20e9 / int(fields[1]))
                if i >= 2:
                    case["samples"].append(sample)
                if i == 0 and profiler:
                    modes = ["setup", "index-only"] + (["binder"] if layout == "unique" else [])
                    counts = {m: allocations([binary, m, "files"], directory, profiler) for m in modes}
                    case["process_allocation_calls"] = counts
                    case["extra_allocation_calls_after_parsing"] = {m: n - counts["setup"] for m, n in counts.items() if m != "setup"}
        case["index_build_ns"] = concurrency.summarize_samples([s["index"]["build_ns"] for s in case["samples"]])
        if layout == "unique":
            case["index_vs_binder"] = {
                metric: {stat: concurrency.paired_delta_ci95(
                    [s["binder"][metric] for s in case["samples"]],
                    [s["index"][metric] for s in case["samples"]], stat=stat)
                    for stat in ("median", "p95")}
                for metric in ("build_ns", "process_rss_kib")
            }
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--pairs", type=int, default=30)
    parser.add_argument("--modules", type=int, default=1000)
    parser.add_argument("--depth", type=int, default=16)
    parser.add_argument("--glibc-memusage", type=Path)
    parser.add_argument("--compare-identities", type=Path,
                        help="require the same source and identity digests as a reference capture")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    expect(min(args.pairs, args.modules, args.depth) > 0, "positive counts required")
    report = capture(args.binary.resolve(strict=True), args.pairs, args.modules, args.depth,
                     args.glibc_memusage and args.glibc_memusage.resolve(strict=True))
    if args.compare_identities:
        reference = json.loads(args.compare_identities.read_text())
        for layout, case in report["cases"].items():
            for field in ("input_sha256", "identity_sha256"):
                expect(case[field] == reference["cases"][layout][field], f"{layout}: {field} differs")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n")
