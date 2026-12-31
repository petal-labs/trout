#!/usr/bin/env python3
"""Measure manifest discovery, source indexing, binding, and one import edit."""
import argparse
import itertools
import json
import os
import subprocess
import tempfile
from pathlib import Path

import namespace_bench as bench
from namespaces import fanout


def fixture(shape):
    if shape == "fanout":
        _, _, files, _, _ = next(fanout(1000, 4, 391, ["unique"]))
    elif shape == "diamond":
        files = {"left.tr": "use leaf\npub fn left() -> i64 { leaf::answer() }",
                 "right.tr": "use leaf\npub fn right() -> i64 { leaf::answer() }",
                 "leaf.tr": "pub fn answer() -> i64 { 7 }",
                 "main.tr": "use left as a\nuse right as b\npub fn count() -> i64 { a::left() + b::right() }"}
    else:
        files = {"main.tr": "use m0\npub fn count() -> i64 { m0::v0() }"}
        for i in range(32):
            files[f"m{i}.tr"] = (f"use m{i+1}\npub fn v{i}() -> i64 {{ m{i+1}::v{i+1}() }}"
                                 if i < 31 else "pub fn v31() -> i64 { 1 }")
    # Retarget a module import while keeping the source references and unit count fixed.
    for value, name in enumerate(["first", "second"], 7):
        files[f"{name}.tr"] = f"pub fn choice_value() -> i64 {{ {value} }}"
    files["main.tr"] = "use first as choice\n" + files["main.tr"]
    files["main.tr"] += "\nfn selected_value() -> i64 { choice::choice_value() }\n"
    return files


def measure_check(binary, package):
    output, metrics = bench.sample(
        [binary, "check", "--json", "--manifest", package], package.parent, os.environ
    )
    bench.expect(json.loads(output) == [], f"unexpected diagnostics for {package}")
    return {"wall_ms": metrics["wall_ms"], "rss_kib": metrics["maxrss_kib"]}


def capture(args):
    binaries = {"baseline": args.baseline.resolve(), "candidate": args.candidate.resolve()}
    if args.pre_series:
        binaries["pre_series"] = args.pre_series.resolve()
    orders = list(itertools.permutations(binaries))
    report = {
        "host": bench.concurrency.host_info(),
        "rounds": args.rounds,
        "warmups": 2,
        "samples": [],
        "fixtures": {},
        "versions": {label: bench.command_version([cli, "--version"]) for label, cli in binaries.items()},
        "binary_sha256": {label: bench.run.sha256_file(cli) for label, cli in binaries.items()},
        "probe_sha256": bench.run.sha256_file(args.probe),
        "rustc": bench.command_version(["rustc", "--version"]),
        "lock_sha256": bench.run.sha256_file(bench.ROOT / "Cargo.lock"),
    }
    std = Path(os.environ.get("TROUT_STD_PATH", bench.ROOT / "std"))
    report["std_sha256"] = bench.digest({
        path.relative_to(std).as_posix(): bench.run.sha256_file(path) for path in std.rglob("*.tr")
    })
    phases = ["discovery_ns", "index_ns", "bind_ns", "units", "source_reads", "cache_hits"]
    for shape in ["chain", "diamond", "fanout"]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "library"
            source.mkdir()
            files = fixture(shape)
            edited_files = dict(files)
            edited_files["main.tr"] = files["main.tr"].replace("use first as choice", "use second as choice", 1)
            report["fixtures"][shape] = {"original": bench.digest(files), "edited": bench.digest(edited_files)}
            for path, contents in files.items():
                dst = source / path
                dst.parent.mkdir(exist_ok=True, parents=True)
                dst.write_text(contents)
            manifest = source / "trout.toml"
            manifest.write_text('[package]\nname="wire"\nversion="1.0.0"\nentry="main.tr"\n')
            app = root / "app"
            app.mkdir()
            (root / "trout.toml").write_text('[workspace]\nmembers=["library","app"]\n')
            consumer = app / "trout.toml"
            consumer.write_text(
                '[package]\nname="app"\nentry="main.tr"\n[dependencies]\nwire={path="../library"}\n'
            )
            (app / "main.tr").write_text("use wire\nfn main() {}\n")
            for round_num in range(-2, args.rounds):
                for edited in [False, True]:
                    (source / "main.tr").write_text((edited_files if edited else files)["main.tr"])
                    times = subprocess.check_output([args.probe.resolve(), source], text=True).split()
                    row = dict(zip(phases, map(int, times), strict=True))
                    row.update(shape=shape, edited=edited, round=round_num + 1)
                    for label in orders[(round_num + edited) % len(orders)]:
                        row[label] = {
                            "direct": measure_check(binaries[label], manifest),
                            "dependency": measure_check(binaries[label], consumer),
                        }
                    if round_num >= 0:
                        report["samples"].append(row)
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("baseline", "candidate", "probe", "out"):
        parser.add_argument(f"--{option}", required=True, type=Path)
    parser.add_argument("--pre-series", type=Path, help="also compare a cumulative baseline")
    parser.add_argument("--rounds", type=int, default=30)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("positive round count required")
    args.out.write_text(json.dumps(capture(args), indent=2) + "\n")
