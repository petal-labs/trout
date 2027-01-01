#!/usr/bin/env python3
"""Compare expanded imports on both revisions with grouped imports on the candidate."""
import argparse
import gzip
import json
import os
import subprocess
import tempfile
from pathlib import Path

import namespace_bench as bench
from namespace_index import allocations


def fixture(root, count, grouped):
    root.mkdir(parents=True)
    members = [f"f{i} as call{i}" for i in range(count)]
    imports = ("use owner::{" + ", ".join(members) + "}" if grouped else
               "\n".join("use owner::" + member for member in members))
    main = imports + f"\nfn main() -> i64 {{ call{count-1}() }}\n"
    owner = "".join(f"pub fn f{i}() -> i64 {{ {i % 97 + 1} }}\n" for i in range(count))
    # The token after the final 'as' is the exact error range on both spellings.
    malformed = imports[:imports.rindex("call")] + "*" + ("}" if grouped else "")
    files = {"main.tr": main, "owner.tr": owner, "invalid.tr": malformed}
    bench.write_sources(root, files)
    return bench.digest(files), malformed.index("*")


def artifact(cli, root, size, env):
    build = [cli, "build", "--release", "--lto=off", "--cache-dir", root / "objects"]
    bench.sample([*build, "-o", "code.o", "main.tr"], root, env)
    bench.sample([*build, "--bin", "-o", "program", "main.tr"], root, env)
    disasm = subprocess.check_output(["objdump", "-dr", "code.o"], cwd=root, text=True)
    symbols = subprocess.check_output(["nm", "--defined-only", "code.o"], cwd=root, text=True)
    output = bench.describe_bench.measure_command([str(root / "program")], cwd=root, env=env)
    bench.expect(output["returncode"] == (size - 1) % 97 + 1, f"unexpected result: {output}")
    return dict(disassembly=bench.digest(disasm), symbols=bench.digest(symbols),
                executable_bytes=(root / "program").stat().st_size, sections=bench.run.elf_sections(root / "program"),
                exit=output["returncode"], stdout=output["stdout"]), output["maxrss_kib"]


def measure(bins, root, count, error_at, env):
    syntax = bins / "namespace_group_syntax"
    out, _ = bench.sample([syntax, "main.tr"], root, env)
    status, parse, fmt, members = out.split()
    bench.expect(status == "ok" and int(members) == count, out)
    out, _ = bench.sample([syntax, "invalid.tr"], root, env)
    status, invalid, start, end = out.split()
    bench.expect(status == "error" and (int(start), int(end)) == (error_at, error_at + 1), out)
    out, _ = bench.sample([bins / "namespace_resolve", root], root, env)
    discover, index, bind, units, reads, _ = map(int, out.split())
    bench.expect((units, reads) == (2, 2), f"unexpected discovery: {out}")
    out, check = bench.sample([bins / "trout", "check", "--json", "main.tr"], root, env)
    bench.expect(not json.loads(out), out)
    return dict(parse_ns=int(parse), format_ns=int(fmt), invalid_ns=int(invalid),
                discover_ns=discover, index_ns=index, bind_ns=bind, units=units, reads=reads, **check)


def check_tail(sides, roots, env):
    """Repeat the smallest whole-process timing to distinguish p95 jitter from syntax cost."""
    labels = list(sides)
    samples = []
    for i in range(-2, 120):
        shift = i % len(labels)
        times = {}
        for label in labels[shift:] + labels[:shift]:
            out, stats = bench.sample([sides[label] / "trout", "check", "--json", "main.tr"], roots[label], env)
            bench.expect(not json.loads(out), out)
            times[label] = stats["wall_ms"]
        if i >= 0:
            samples.append(times)
    return dict(samples=samples, p95={
        f"{a}-{b}": bench.concurrency.paired_delta_ci95(
            [s[a] for s in samples], [s[b] for s in samples], stat="p95")
        for a, b in (("parent", "repeat"), ("single", "group"))})


def run(args):
    sides = {"parent": args.parent.resolve(), "repeat": args.parent.resolve(),
             "single": args.candidate.resolve(), "group": args.candidate.resolve()}
    labels = list(sides)
    report = dict(host=bench.concurrency.host_info(), affinity=sorted(os.sched_getaffinity(0)),
                  versions={k: bench.command_version([v / "trout", "--version"]) for k, v in sides.items()},
                  binaries={k: {name: bench.run.sha256_file(v / name)
                                for name in ("trout", "namespace_resolve", "namespace_group_syntax")}
                            for k, v in sides.items()},
                  runtime=bench.run.sha256_file(Path(os.environ["TROUT_RT_ARCHIVE"])),
                  lock=bench.run.sha256_file(bench.ROOT / "Cargo.lock"),
                  std=bench.digest({p.relative_to(bench.ROOT / "std").as_posix(): bench.run.sha256_file(p)
                                    for p in (bench.ROOT / "std").rglob("*.tr")}),
                  rustc=bench.command_version(["rustc", "-Vv"]), rounds=args.rounds, warmups=2, cases={})
    for count in (1, 10, 100, 1000):
        with tempfile.TemporaryDirectory() as tmp:
            env = dict(os.environ, TROUT_CACHE_DIR=tmp + "/cache")
            roots = {k: Path(tmp) / ("parent" if k == "repeat" else k) for k in sides}
            cases = report["cases"][count] = dict(fixtures={}, allocations={}, artifacts={}, program_rss_kib={}, samples=[], comparison={})
            errors = {}
            for label in ("parent", "single", "group"):
                root, bins = roots[label], sides[label]
                cases["fixtures"][label], errors[label] = fixture(root, count, label == "group")
                cases["artifacts"][label], cases["program_rss_kib"][label] = artifact(bins / "trout", root, count, env)
                bench.expect(cases["artifacts"][label] == cases["artifacts"]["parent"], "generated code differs")
                cases["allocations"][label] = allocations([bins / "trout", "check", "main.tr"], root, args.profiler)
            bench.expect(cases["fixtures"]["parent"] == cases["fixtures"]["single"], "control sources differ")
            bindings = {}
            for label in ("single", "group"):
                listing, _ = bench.sample([sides[label] / "namespace_resolve", roots[label], "--bindings"],
                                          roots[label], env)
                bench.expect(len(listing.splitlines()) == count, "one declaration required per alias")
                bindings[label] = bench.digest(listing)
            bench.expect(bindings["single"] == bindings["group"], "resolved declaration IDs differ")
            cases["bindings"] = bindings
            errors["repeat"] = errors["parent"]
            for i in range(-2, args.rounds):
                shift = i % len(labels)
                order = labels[shift:] + labels[:shift]
                row = {k: measure(sides[k], roots[k], count, errors[k], env) for k in order}
                if i >= 0:
                    cases["samples"].append(row)
            for metric in ("parse_ns", "format_ns", "invalid_ns", "bind_ns", "wall_ms", "maxrss_kib"):
                values = {k: [r[k][metric] for r in cases["samples"]] for k in sides}
                cases["comparison"][metric] = {
                    f"{a}-{b}": {s: bench.concurrency.paired_delta_ci95(values[a], values[b], stat=s)
                                 for s in ("median", "p95")}
                    for a, b in (("parent", "repeat"), ("parent", "single"), ("single", "group"))}
            if count == 1:
                cases["check_tail"] = check_tail(sides, roots, env)
            with gzip.open(args.output, "wt") as dest:
                json.dump(report, dest, separators=(",", ":"))
            print(f"completed {count} imports", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ("parent", "candidate", "profiler", "output"):
        parser.add_argument("--" + opt, type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=30)
    run(parser.parse_args())
