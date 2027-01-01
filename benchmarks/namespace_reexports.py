#!/usr/bin/env python3
"""Measure direct imports and explicit facades on identical declaration graphs (#399)."""
import argparse
import gzip
import itertools
import json
import os
import shutil
from pathlib import Path
import subprocess
import tempfile

import namespace_bench as bench


def fixture(root, case, public):
    lib, app = root / "web", root / "app"
    lib.mkdir(parents=True)
    app.mkdir()
    (root / "trout.toml").write_text('[workspace]\nmembers=["app","web"]\n')
    for path in (lib, app):
        deps = '[dependencies]\nweb={path="../web"}\n' if path == app else ''
        (path / "trout.toml").write_text(f'[package]\nname="{path.name}"\nentry="main.tr"\n' + deps)
    count = 1000 if case == "wide" else 2
    (lib / "owner.tr").write_text("".join(
        f"pub fn f{i}() -> i64\n" + ("    ens ret >= 0\n" if i < 2 else "") +
        f"{{ {i + 1} }}\n" for i in range(count)))
    modifier = "pub " if public else ""
    if case == "wide":
        api = "".join(f"{modifier}use owner::f{i} as item{i}\n" for i in range(count))
        selected = "item0"
    elif case == "diamond":
        for arm in ("left", "right"):
            (lib / f"{arm}.tr").write_text(f"{modifier}use owner::f0 as pick\n")
        api = "".join(f"{modifier}use {arm}::pick as {arm}Pick\n" if public else
                      f"use {arm}\nuse owner::f0 as {arm}Pick\n" for arm in ("left", "right"))
        selected = "leftPick"
    else:
        previous = "owner::f0"
        for depth in range(1, int(case)):
            name = f"layer{depth}"
            source = (f"pub use {previous} as pick\n" if public else
                      (f"use layer{depth-1}\n" if depth > 1 else "") + "use owner::f0 as pick\n")
            (lib / f"{name}.tr").write_text(source)
            previous = name + "::pick"
        api = (f"pub use {previous} as pick\n" if public else
               (f"use {previous.split('::')[0]}\n" if previous != "owner::f0" else "") +
               "use owner::f0 as pick\n")
        selected = "pick"
    (lib / "main.tr").write_text(api)
    imported = selected if public else "owner::f0"
    (app / "main.tr").write_text(f"use web::{imported} as call\nfn main() -> i64 ens ret >= 0 {{ call() }}\n")
    return app / "trout.toml"


def artifacts(cli, root, wasm_rt):
    env = dict(os.environ, TROUT_CACHE_DIR=str(root / "cache"))
    args = ["--manifest", root / "app/trout.toml"]
    result = {}
    output, _ = bench.sample([cli, "verify", "--strict", "--json", *args], root, env)
    proof = json.loads(output)
    bench.expect(proof["verified"], "unproved benchmark fixture")
    result["obligations"] = proof["total_obligations"]
    result["reports"] = len(proof["reports"])
    result["proofs"] = sorted(r["symbol"] for r in proof["reports"] if r["has_obligations"])
    for target, flags in (("native", []), ("wasm", ["--target", "wasm32-unknown-unknown",
                                                   "--runtime-archive", wasm_rt])):
        binary = root / target
        build = [cli, "build", "--release", "--lto=off", *flags, "--cache-dir", root / "objects", *args]
        output, measures = bench.sample([*build, "--bin", "-o", binary, "--json"], root, env)
        obj = root / (target + ".o")
        bench.sample([*build, "-o", obj], root, env)
        symbols = subprocess.check_output(["llvm-nm", "--defined-only", obj], text=True)
        calls = subprocess.check_output(["llvm-objdump", "-dr", obj], text=True).splitlines()[2:]
        subprocess.run(["llvm-strip", "-o", root / "stripped", binary], check=True)
        if target == "native":
            runtime = bench.describe_bench.measure_command([str(binary)], cwd=root, env=env)
            bench.expect(runtime["returncode"] == 1, "unexpected native result")
            result["runtime"] = {k: runtime[k] for k in ("maxrss_kib", "wall_ms", "returncode")}
            sections = bench.run.elf_sections(binary)
        else:
            sections = subprocess.check_output(["llvm-size", "-A", binary], text=True).splitlines()[1:]
        result[target] = dict(sections=sections, stripped_bytes=(root / "stripped").stat().st_size,
                              symbols=sorted(line.split()[-1] for line in symbols.splitlines() if line.strip()),
                              disassembly_hash=bench.digest(calls), build=measures,
                              cache_hit=json.loads(output)["object_cache_hit"])
    return result


def remapping(sides, rounds):
    # Restore the seed at the same path: native cache authentication is tied to its directory.
    commands = {}
    for side, (cli, root, manifest) in sides.items():
        if side == "repeat":
            continue
        env = dict(os.environ, TROUT_CACHE_DIR=str(root / "cache"))
        build = [cli, "build", "--release", "--lto=off", "--bin", "-o", root / "native",
                 "--cache-dir", root / "objects", "--json", "--manifest", manifest]
        verify = [cli, "verify", "--strict", "--cache-dir", root / "proofs", "--json", "--manifest", manifest]
        for cmd, cache in ((build, "objects"), (verify, "proofs")):
            bench.sample(cmd, root, env)
            shutil.copytree(root / cache, root / ("seed-" + cache))
        binding = root / ("web/left.tr" if side == "facade" else "app/main.tr")
        commands[side] = (root, env, build, verify, binding, binding.read_text())
    rows = []
    orders = list(itertools.permutations(commands))
    for i in range(-2, rounds):
        row = {}
        for side in orders[i % len(orders)]:
            root, env, build, verify, binding, original = commands[side]
            for cache in ("objects", "proofs"):
                shutil.rmtree(root / cache)
                shutil.copytree(root / ("seed-" + cache), root / cache)
            row[side] = {}
            for label, expected in (("unchanged", 1), ("retargeted", 2)):
                binding.write_text(original if expected == 1 else original.replace("owner::f0", "owner::f1"))
                output, metrics = bench.sample(build, root, env)
                hit = json.loads(output)["object_cache_hit"]
                status = subprocess.run([root / "native"], cwd=root, check=False).returncode
                bench.expect(status == expected and hit == (label == "unchanged"), f"stale result {status}, hit {hit}")
                output, proof_metrics = bench.sample(verify, root, env)
                proof = json.loads(output)
                hits, count = proof["disk_proof_hits"], len(proof["reports"])
                bench.expect(proof["verified"] and (hits == count) == (expected == 1),
                             f"{side}/{label}: unexpected proof replay {hits}/{count}")
                row[side][label] = dict(build=metrics, verify=proof_metrics, cache_hit=hit,
                                        result=status, disk_proof_hits=hits, reports=count)
            binding.write_text(original)
        if i >= 0:
            rows.append(row)
    return rows


def run(args):
    parent, candidate, wasm = (p.resolve() for p in (args.parent, args.candidate, args.wasm_rt))
    report = dict(host=bench.concurrency.host_info(), rounds=args.rounds, warmups=2, cases={},
                  binaries={str(p.name) + "_" + label: [bench.command_version([p, "--version"]),
                                                        bench.run.sha256_file(p)]
                            for label, p in (("parent", parent), ("candidate", candidate))},
                  wasm_rt=bench.run.sha256_file(wasm), native_rt=bench.run.sha256_file(Path(os.environ["TROUT_RT_ARCHIVE"])),
                  lock=bench.run.sha256_file(bench.ROOT / "Cargo.lock"),
                  affinity=sorted(os.sched_getaffinity(0)))
    report["rustc"] = bench.command_version(["rustc", "-Vv"])
    report["standard_library"] = bench.digest({p.relative_to(bench.ROOT / "std").as_posix(): bench.run.sha256_file(p)
                                              for p in (bench.ROOT / "std").rglob("*.tr")})
    with tempfile.TemporaryDirectory() as tmp:
        for case in ("wide", "diamond", "1", "8", "32"):
            rows = []
            data = report["cases"][case] = dict(samples=rows, comparison={}, fixture_hashes={})
            sides = {}
            for label, binary, public in (("parent", parent, False), ("direct", candidate, False),
                                          ("facade", candidate, True)):
                root = Path(tmp) / case / label
                manifest = fixture(root, case, public)
                sides[label] = (binary, root, manifest)
                data["fixture_hashes"][label] = bench.digest({p.relative_to(root).as_posix(): p.read_text()
                                                             for p in root.rglob("*") if p.is_file()})
            bench.expect(data["fixture_hashes"]["parent"] == data["fixture_hashes"]["direct"],
                         "direct control inputs differ")
            sides["repeat"] = sides["parent"]
            orders = list(itertools.permutations(sides))
            for i in range(-2, args.rounds):
                row = {}
                for side in orders[i % len(orders)]:
                    cli, root, manifest = sides[side]
                    env = dict(os.environ, TROUT_CACHE_DIR=str(root / "cache"))
                    metrics = row[side] = {}
                    probe = cli.parent / "examples/namespace_resolve"
                    out, metrics["load"] = bench.sample([probe, root / "web"], root, env)
                    discover, index, bind, units, reads, hits = map(int, out.split())
                    metrics["load"].update(discover_ns=discover, index_ns=index, bind_ns=bind,
                                           units=units, reads=reads, hits=hits)
                    for phase, cmd in (("check", ["check"]), ("surface", ["query", "surface"])):
                        output, metrics[phase] = bench.sample([cli, *cmd, "--json", "--manifest", manifest], root, env)
                        records = json.loads(output)
                        if phase == "check":
                            bench.expect(not records, str(records[:1]))
                        else:
                            metrics[phase]["entries"] = len(records)
                if i >= 0:
                    rows.append(row)
            metrics = [*itertools.product(("load", "check", "surface"), ("wall_ms", "maxrss_kib")),
                       ("load", "discover_ns"), ("load", "bind_ns")]
            for phase, metric in metrics:
                series = {s: [row[s][phase][metric] for row in rows] for s in sides}
                data["comparison"][f"{phase}/{metric}"] = {
                    f"{a}-{b}": {stat: bench.concurrency.paired_delta_ci95(series[a], series[b], stat=stat)
                                 for stat in ("median", "p95")}
                    for a, b in (("parent", "repeat"), ("parent", "direct"), ("direct", "facade"))}
            if case == "diamond":
                data["artifacts"] = {s: artifacts(cli, root, wasm) for s, (cli, root, _) in sides.items()
                                     if s != "repeat"}
                for side in ("direct", "facade"):
                    for target in ("native", "wasm"):
                        for field in ("stripped_bytes", "symbols", "disassembly_hash"):
                            bench.expect(data["artifacts"][side][target][field] ==
                                         data["artifacts"]["parent"][target][field], f"{side}/{target}/{field}")
                    for key in ("proofs", "obligations", "reports"):
                        bench.expect(data["artifacts"][side][key] == data["artifacts"]["parent"][key],
                                     f"changed proof {key}")
                data["remap"] = remapping(sides, args.rounds)
            with gzip.open(args.output, "wt") as output:
                json.dump(report, output, separators=(",", ":"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ("parent", "candidate", "wasm-rt", "output"):
        parser.add_argument("--" + opt, type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=30)
    run(parser.parse_args())
