#!/usr/bin/env python3
"""Compare strict verifier replay across declaration owners and source edits."""
import argparse
import gzip
import json
import os
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

from describe_bench import measure_command
from namespace_bench import concurrency, digest, write_sources
from run import sha256_file


EDITS = ("warm", "alias", "retarget", "contract", "layout", "unrelated")


def corpus(count, shared, edit):
    files = {}
    for i in range(count):
        name = "value" if shared else f"value_{i}"
        bound = str(i) if edit != "contract" or i != 0 else "0 + 0"
        fields = "n: i64, tag: bool" if edit == "layout" and i == 0 else "n: i64"
        files[f"m{i}.tr"] = (
            f"pub struct Record{i} {{ {fields} }}\n"
            f"pub fn {name}(x: i64) -> i64 req x == {bound} ens ret == x {{ x }}\n"
        )
    if edit == "unrelated":
        files[f"m{count - 1}.tr"] += "fn spare() -> i64 { 2 }\n"
    selected = 1 if edit == "retarget" else 0
    alias = "renamed" if edit == "alias" else "read"
    name = "value" if shared else f"value_{selected}"
    files["main.tr"] = (f"use m{selected}::{name} as {alias}\n"
                        f"fn caller() -> i64 ens ret == 0 {{ {alias}(0) }}\n")
    return files


def sample(binary, root, sources, phase):
    write_sources(root, sources)
    args = ["verify", "--strict", "--json", "--cache-dir", "cache", "main.tr",
            *sorted(name for name in sources if name != "main.tr")]
    result = measure_command([str(binary), *args], cwd=root, env={**os.environ, "TROUT_TRACE_PROOF_RECHECKS": "1"})
    if result["returncode"] != int(phase == "retarget"):
        raise ValueError(f"{phase}: {result['stderr']} {result['stdout'][:800]}")
    report = json.loads(result["stdout"])
    verdicts = {r["symbol"]: r["status"] for r in report["reports"]}
    expected = len(sources) + int(phase == "unrelated")
    if len(verdicts) != expected or len(report["reports"]) != expected:
        raise ValueError(f"{phase}: expected {expected} distinct function reports")
    failures = {s for s, verdict in verdicts.items() if verdict != "proven"}
    if report["check_diagnostics"] or failures != ({"caller"} if phase == "retarget" else set()):
        raise ValueError(f"{phase}: unexpected diagnostics or verdicts {failures}")
    if phase == "retarget" and verdicts["caller"] != "refuted":
        raise ValueError("retargeted precondition must produce a counterexample")
    hits = report["disk_proof_hits"]
    # Older compilers expose only aggregate hits. The opt-in verifier trace
    # identifies individual rechecks in a mixed run without changing CLI JSON.
    traced = sorted(line.split("\t", 1)[1] for line in result["stderr"].splitlines()
                    if line.startswith("proof-recheck\t"))
    if traced and (len(traced) != len(verdicts) - hits or set(traced) - verdicts.keys()):
        raise ValueError(f"{phase}: recheck trace disagrees with reports or disk hits")
    if traced or hits == len(verdicts):
        rechecked = traced
    else:
        rechecked = sorted(verdicts) if hits == 0 else None
    return {
        "rechecked_symbols": rechecked, "reports_without_a_disk_hit": len(verdicts) - hits,
        "wall_ms": result["wall_ms"], "maxrss_kib": result["maxrss_kib"],
        "vcs": report["total_obligations"], "verdicts": verdicts,
        "disk_hits": report["disk_proof_hits"], "disk_writes": report["disk_proof_writes"],
    }


def capture(binaries, count, pairs):
    runs = []
    for pair in range(pairs):
        for layout in ("same-name", "unique"):
            for lane in (list(reversed(binaries)) if pair % 2 else binaries):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    source = corpus(count, layout == "same-name", "cold")
                    phases = {"cold": sample(binaries[lane], root, source, "cold")}
                    (root / "cache").rename(root / "seed")
                    for phase in EDITS:
                        shutil.copytree(root / "seed", root / "cache")
                        phases[phase] = sample(binaries[lane], root,
                                               corpus(count, layout == "same-name", phase), phase)
                        shutil.rmtree(root / "cache")
                    if phases["warm"]["disk_hits"] != len(phases["cold"]["verdicts"]):
                        raise ValueError(f"{lane} {layout}: incomplete warm replay")
                    runs.append(dict(pair=pair, layout=layout, lane=lane,
                                     source_hash=digest(source), phases=phases))
    return runs


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--parent", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--modules", type=int, default=100)
    parser.add_argument("--pairs", type=int, default=7)
    parser.add_argument("--out", type=Path, required=True)
    opts = parser.parse_args()
    if opts.modules < 2 or opts.pairs < 1:
        parser.error("at least two modules and one pair required")
    binaries = {k: getattr(opts, k).resolve() for k in ("parent", "candidate")}
    tools = {k: {"version": subprocess.check_output([b, "--version"], text=True).strip(),
                 "sha256": sha256_file(b)} for k, b in binaries.items()}
    runs = capture(binaries, opts.modules, opts.pairs)
    with gzip.open(opts.out, "wt", encoding="utf-8") as output:
        affinity = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None
        json.dump(dict(tools=tools, host=concurrency.host_info(), affinity=affinity,
                       modules=opts.modules, pairs=opts.pairs, runs=runs), output)
    for layout in ("same-name", "unique"):
        for phase in ("cold", *EDITS):
            medians = [statistics.median(r["phases"][phase]["wall_ms"] for r in runs
                                         if r["layout"] == layout and r["lane"] == k) for k in binaries]
            print(layout, phase, *(f"{m:.2f}" for m in medians))
