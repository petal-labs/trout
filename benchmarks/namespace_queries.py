#!/usr/bin/env python3
"""Paired cold and warm namespace requests through the installed CLI and LSP."""
import argparse
import gzip
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from time import perf_counter_ns

import namespace_bench as bench
sys.path.insert(0, str(bench.ROOT / "ci"))
from test_protocols import Client, position, resources


def fixture(root, count):
    files = {f"m{i}.tr": f"pub fn value{i}() -> i64 {{ {i} }}\n" for i in range(count)}
    files["trout.toml"] = '[package]\nname="demo"\nentry="main.tr"\n'
    files["main.tr"] = "".join(f"use m{i}\n" for i in range(count)) + "fn main() -> i64 { m0::value0() }\n"
    bench.write_sources(root, files)
    return files


def timed(call):
    start = perf_counter_ns()
    reply = call()
    ms = (perf_counter_ns() - start) / 1e6
    return reply, dict(wall_ms=ms, bytes=len(json.dumps(reply, separators=(",", ":")).encode()))


def capture(cli, root, files, candidate):
    data = {}
    uri = (root / "main.tr").as_uri()
    doc = {"uri": uri}
    text = files["main.tr"]
    pos = dict(textDocument=doc, position=position(text, "value0"))
    with subprocess.Popen([cli, "lsp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, cwd=root) as child:
        try:
            start = perf_counter_ns()
            c = Client(child, "lsp")
            c.request("initialize", {"rootUri": root.as_uri()})
            c.notify("textDocument/didOpen", {"textDocument": dict(doc, text=text, version=1)})
            assert not c.diagnostics(uri)
            def request(method, params):
                return c.request("textDocument/" + method, params)
            definition = request("definition", pos)
            data["cold"] = dict(wall_ms=(perf_counter_ns() - start) / 1e6, **resources(child.pid))
            assert definition["uri"] == (root / "m0.tr").as_uri(), definition
            # Include the first reverse lookup so "index" measures a fully usable
            # navigation index even when the first definition uses a direct binding.
            assert len(request("references", dict(pos, context={"includeDeclaration": True}))) == 2
            data["index"] = dict(wall_ms=(perf_counter_ns() - start) / 1e6, **resources(child.pid))
            for method, params in (("completion", pos), ("definition", pos),
                                   ("references", dict(pos, context={"includeDeclaration": True})),
                                   ("rename", dict(pos, newName="replacement"))):
                reply, data[method] = timed(lambda: request(method, params))
                if method == "completion" and candidate:
                    assert [item["label"] for item in reply] == ["value0"]
                elif method == "definition":
                    assert reply == definition
                elif method == "references":
                    assert len(reply) == 2, reply
                elif method == "rename":
                    assert sum(map(len, reply["changes"].values())) == 2, reply
            count = lambda: c.request("trout/namespaceStats", {})["parsed_units"]
            before = count() if candidate else None
            start = perf_counter_ns()
            c.notify("textDocument/didChange", dict(textDocument=dict(doc, version=2),
                                                   contentChanges=[{"text": text.replace("value0() }", "value0() + 1 }")}]))
            assert not c.diagnostics(uri)
            assert request("definition", pos) == definition
            data["edit"] = dict(wall_ms=(perf_counter_ns() - start) / 1e6, **resources(child.pid))
            data["edit"]["parsed_units"] = count() - before if candidate else None
            if candidate:
                assert data["edit"]["parsed_units"] == 1
            c.request("shutdown", {})
            c.notify("exit", None)
            assert child.wait(timeout=10) == 0
        finally:
            if child.poll() is None:
                child.kill()
    args = ["--manifest", root / "trout.toml", "--json"]
    for mode in ["surface", "filtered"]:
        cmd = [cli, "query", "surface", *args]
        if mode == "filtered" and candidate:
            cmd.extend(["--module", "demo::m0"])
        out, data[mode] = bench.sample(cmd, root, os.environ)
        value = json.loads(out)
        if mode == "filtered" and candidate:
            assert [s["canonical_path"] for s in value["results"]] == ["demo::m0::value0"]
        else:
            assert len(value) == len(files) - 2, len(value)
        data[mode]["bytes"] = len(out.encode())
    return data


def run(args):
    lanes = {"base": args.base.resolve(), "repeat": args.base.resolve(), "candidate": args.candidate.resolve()}
    report = dict(host=bench.concurrency.host_info(), affinity=sorted(os.sched_getaffinity(0)),
                  versions={k: bench.command_version([v, "--version"]) for k, v in lanes.items()},
                  binaries={k: bench.run.sha256_file(v) for k, v in lanes.items()},
                  rustc=bench.command_version(["rustc", "-Vv"]), rounds=args.rounds, warmups=2, cases={})
    for size in (100, 1000):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = fixture(root, size)
            rows = []
            for i in range(-2, args.rounds):
                names = list(lanes)
                shift = i % len(names)
                row = {k: capture(lanes[k], root, files, k == "candidate") for k in names[shift:] + names[:shift]}
                if i >= 0:
                    rows.append(row)
            comparisons = {}
            for phase, metrics in rows[0]["base"].items():
                for key in ("wall_ms", "rss_kib", "maxrss_kib"):
                    if key not in metrics:
                        continue
                    for side in ("repeat", "candidate"):
                        comparisons[f"{side}/{phase}/{key}"] = {
                            stat: bench.concurrency.paired_delta_ci95(
                                [r["base"][phase][key] for r in rows], [r[side][phase][key] for r in rows], stat=stat)
                            for stat in ("median", "p95")}
            report["cases"][size] = dict(source_hash=bench.digest(files), samples=rows, comparisons=comparisons)
            with gzip.open(args.output, "wt") as dest:
                json.dump(report, dest, separators=(",", ":"))
            print(f"completed {size} modules", flush=True)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--candidate", type=Path, required=True)
    ap.add_argument("--base", type=Path)
    ap.add_argument("--output", type=Path)
    ap.add_argument("--smoke", action="store_true", help="Validate the candidate once on 100 modules")
    ap.add_argument("--rounds", type=int, default=30)
    args = ap.parse_args()
    if args.smoke:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            capture(args.candidate.resolve(), root, fixture(root, 100), True)
    elif args.base is None or args.output is None or args.rounds < 1:
        ap.error("paired measurements require --base, --output and a positive round count")
    else:
        run(args)
