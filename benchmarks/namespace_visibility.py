#!/usr/bin/env python3
"""Compare #398 with its parent on a 100-module library and a workspace consumer."""
import argparse
import gzip
import itertools
import json
import os
import tempfile
from pathlib import Path

import namespace_bench as bench


def fixture(root, package_modifier):
    lib = root / "lib"
    app = root / "app"
    lib.mkdir(parents=True)
    app.mkdir()
    (root / "trout.toml").write_text('[workspace]\nmembers=["lib","app"]\n')
    (lib / "trout.toml").write_text('[package]\nname="wire"\nentry="main.tr"\n')
    (app / "trout.toml").write_text('[package]\nname="app"\nentry="main.tr"\n'
                                   '[dependencies]\nwire={path="../lib"}\n')
    (app / "main.tr").write_text("use wire\nfn main() -> i64 { wire::answer() }\n")
    modifiers = ["", package_modifier, "pub "]
    for i in range(100):
        (lib / f"m{i}.tr").write_text("".join(
            f"{modifiers[j % 3]}fn f{i}_{j}() -> i64 {{ {j} }}\n" for j in range(100)))
    imports = "".join(f"use m{i}\n" for i in range(100))
    body = " + ".join(f"m{i}::f{i}_1()" for i in range(100))
    entry = lib / "main.tr"
    entry.write_text(imports + f"pub fn answer() -> i64 {{ {body} }}\n")
    return entry


def run(args):
    report = {"rounds": args.rounds, "warmups": 2, "host": bench.concurrency.host_info(),
              "samples": [], "builds": {}, "inputs": {},
              "target": "native", "rustc": bench.command_version(["rustc", "-Vv"]),
              "affinity": sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None,
              "lock_sha256": bench.run.sha256_file(bench.ROOT / "Cargo.lock"),
              "runtime_sha256": bench.run.sha256_file(Path(os.environ["TROUT_RT_ARCHIVE"]))}
    with tempfile.TemporaryDirectory() as tmp:
        commands = {}
        for name, cli, probe in [("parent", args.parent, args.parent_probe),
                                  ("candidate", args.candidate, args.candidate_probe)]:
            root = Path(tmp) / name
            entry = fixture(root, "" if name == "parent" else "pub(package) ")
            cli, probe = cli.resolve(), probe.resolve()
            manifest = root / "app/trout.toml"
            std = (args.parent_std if name == "parent" else args.candidate_std).resolve()
            env = dict(os.environ, TROUT_CACHE_DIR=str(root / "cache"), TROUT_STD_PATH=str(std))
            report["inputs"][name] = dict(version=bench.command_version([cli, "--version"]),
                                          binary_sha256=bench.run.sha256_file(cli),
                                          probe_sha256=bench.run.sha256_file(probe),
                                          std_sha256=bench.digest({str(p.relative_to(std)): bench.run.sha256_file(p)
                                                                  for p in std.rglob("*.tr")}),
                                          fixture=bench.digest({str(p.relative_to(root)): p.read_text()
                                                                for p in root.rglob("*.tr")}))
            build = [cli, "build", "--bin", "-o", "program", "--json", "--cache-dir", "objects",
                     "--manifest", manifest]
            builds = report["builds"][name] = {}
            for phase in ["clean", "warm"]:
                output, metrics = bench.sample(build, root, env)
                hit = json.loads(output)["object_cache_hit"]
                bench.expect(hit == (phase == "warm"), f"{name}/{phase} invalid cache result")
                builds[phase] = dict(metrics, object_cache_hit=hit)
            runtime = bench.describe_bench.measure_command([str(root / "program")], cwd=root, env=env)
            bench.expect(runtime["returncode"] == 100, "wrong program result")
            builds["runtime"] = {k: runtime[k] for k in ("returncode", "wall_ms", "maxrss_kib")}
            builds["sections"] = bench.run.elf_sections(root / "program")
            builds["stripped_bytes"] = bench.run.stripped_size(root / "program", root)
            original = entry.read_text()
            replacement = "fn answer" if name == "parent" else "pub(package) fn answer"
            entry.write_text(original.replace("pub fn answer", replacement))
            denied = bench.describe_bench.measure_command(list(map(str, build)), cwd=root, env=env)
            message = denied["stderr"] + denied["stdout"]
            bench.expect(denied["returncode"] and "answer" in message, "warm build accepted private API")
            builds["denied"] = {key: denied[key] for key in ("wall_ms", "maxrss_kib", "returncode")}
            builds["denied"]["diagnostic"] = message.replace(str(root) + "/", "")
            entry.write_text(original)
            restored, _ = bench.sample(build, root, env)
            builds["restored_hit"] = json.loads(restored)["object_cache_hit"]
            commands[name] = (cli, probe, manifest, root, env)
        commands["repeat"] = commands["parent"]
        orders = list(itertools.permutations(commands))
        for i in range(-2, args.rounds):
            row = {}
            for name in orders[i % len(orders)]:
                cli, probe, manifest, root, env = commands[name]
                phases, metrics = bench.sample([probe, root / "lib"], root, env)
                discover, index, bind, units, reads, hits = map(int, phases.split())
                bench.expect(units == 101, f"only {units} modules bound")
                data = row[name] = {"load": dict(metrics, discover_ns=discover, index_ns=index,
                                                 bind_ns=bind, units=units, reads=reads, hits=hits)}
                for phase, flags in [("check", ["check"]), ("surface", ["query", "surface"])]:
                    output, data[phase] = bench.sample([cli, *flags, "--json", "--manifest", manifest],
                                                       root, env)
                    records = json.loads(output)
                    if phase == "check":
                        bench.expect(records == [], "unexpected diagnostic")
                    else:
                        data[phase]["entries"] = len(records)
                        bench.expect(len(records) == (3301 if name == "candidate" else 10002),
                                     f"{name} surface size {len(records)}")
            if i >= 0:
                report["samples"].append(row)
    report["comparison"] = {}
    for phase, metrics in [("load", ["bind_ns", "wall_ms", "maxrss_kib"]),
                           ("check", ["wall_ms", "maxrss_kib"]), ("surface", ["wall_ms", "maxrss_kib"])]:
        for metric in metrics:
            series = {name: [row[name][phase][metric] for row in report["samples"]] for name in commands}
            report["comparison"][phase + "/" + metric] = {
                name: {stat: bench.concurrency.paired_delta_ci95(series["parent"], series[name], stat=stat)
                       for stat in ("median", "p95")} for name in ("candidate", "repeat")}
    with gzip.open(args.output, "wt") as output:
        json.dump(report, output, separators=(",", ":"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ["parent", "candidate", "parent-probe", "candidate-probe", "parent-std", "candidate-std", "output"]:
        parser.add_argument("--" + opt, type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=30)
    run(parser.parse_args())
