#!/usr/bin/env python3
"""Paired native namespace workloads. See benchmarks/README.md for commands."""
import argparse
import gzip
import hashlib
import itertools
import json
import math
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# The existing suite's modules are also importable when run as a script.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import concurrency
import describe_bench
import namespaces
import run

ROOT = Path(__file__).resolve().parent.parent
SEED = 391
WORKFLOW_EXPORTS = ["trout_alpha_value", "trout_beta_value", "trout_main"]
MODULE_PREFIX = "pkg__7x3c6c6f6f73653e__"
MODULE_EXPORTS = sorted(["trout_main", *(f"trout_{MODULE_PREFIX}{m}__{m}_value" for m in ("alpha", "beta"))])
TEST = """use std::time

@test
fn observes_value() ! Clock, IO {
    let t = match time::system_now() {
        Ok(v) => v,
        Err(_) => {
            assert(false)
            return
        },
    }
    println(t.secs)
    println(t.nanos as i64)
    println(selected())
}
"""


def workflow(edit=None, explicit=True, paired_test=True):
    target = "beta" if edit == "import" else "alpha"
    value = 8 if edit == "body" else 7
    bound = 1 if edit == "contract" else 0
    files = {
        "main.tr": f"use {target}\n\nfn selected() -> i64 {{\n    {target}::{target}_value()\n}}\n\n"
                   + namespaces.main_function(["println(selected())"]),
        "alpha.tr": f"pub fn alpha_value() -> i64\n  ens ret >= {bound}\n{{\n    {value}\n}}\n",
        "beta.tr": "pub fn beta_value() -> i64 {\n    13\n}\n",
        "unrelated.tr": f"fn unused() -> i64 {{\n    {int(edit == 'unrelated')}\n}}\n",
        # The test exercises the entry module's private selector.
        ("main.spec.tr" if paired_test else "test.tr"): ("use selected\n\n" if explicit and not paired_test else "") + TEST,
    }
    return files, f"{13 if target == 'beta' else value}\n"


def write_sources(directory, files):
    for name, source in files.items():
        path = directory / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(source.encode())


def digest(files):
    return hashlib.sha256(json.dumps(files, sort_keys=True).encode()).hexdigest()


def command_version(command):
    return subprocess.check_output(command, text=True, stderr=subprocess.STDOUT).strip()


def linker_version():
    if os.name == "nt":
        command = [os.environ.get("TROUT_LINKER", "lld-link"), "--version"]
    elif sys.platform == "darwin":
        command = [os.environ.get("TROUT_LINKER", "ld"), "-v"]
    else:
        command = [shutil.which("ld.lld") or "ld", "--version"]
    result = subprocess.run(command, capture_output=True, text=True)
    return (result.stdout + result.stderr).strip().splitlines()[0]


def toolchain(root, profile):
    root = root.resolve()
    target = root / "target"
    binary = target / profile / ("trout.exe" if os.name == "nt" else "trout")
    archive = target / ("runtime" if profile == "release" else profile) / (
        "trout_rt.lib" if os.name == "nt" else "libtrout_rt.a")
    sha = command_version(["git", "-C", str(root), "rev-parse", "HEAD"])
    version = command_version([binary, "--version"])
    if not version.endswith("+" + sha):
        raise ValueError(f"{binary} does not identify checkout {sha}: {version}")
    std = root / "std"
    sources = {p.relative_to(std).as_posix(): run.sha256_file(p) for p in sorted(std.rglob("*.tr"))}
    if not sources:
        raise ValueError(f"missing standard library in {root}")
    meta = dict(commit=sha, version=version, cli=run.sha256_file(binary), rt=run.sha256_file(archive),
                std=digest(sources), lock=run.sha256_file(root / "Cargo.lock"))
    env = {**os.environ, "TROUT_STD_PATH": str(std), "TROUT_RT_ARCHIVE": str(archive)}
    return binary, env, meta


def sample(cmd, directory, env):
    result = describe_bench.measure_command(list(map(str, cmd)), cwd=directory, env=env)
    if result["returncode"]:
        raise ValueError(f"{cmd} exited {result['returncode']}: {result['stderr']} {result['stdout'][:800]}")
    return result["stdout"], {k: result[k] for k in ("wall_ms", "maxrss_kib")}


def expect(condition, message):
    if not condition:
        raise ValueError(message)


def check_proof(result):
    expect(result["verified"] and any(r["symbol"] in ("alpha_value", MODULE_PREFIX + "alpha__alpha_value") and r["has_obligations"]
               and r["status"] == "proven" for r in result["reports"]), "missing alpha_value proof")


def lifecycle(side, directory, backend):
    binary, env, _ = side
    original, expected = workflow()
    write_sources(directory, original)
    inputs = [p for p in original if p != "main.spec.tr"]
    phases = {}
    commands = {}
    counters = {}

    def invoke(name, args):
        commands[name] = list(args)
        raw, phases[name] = sample([binary, *args], directory, env)
        return json.loads(raw)

    for name in ("cold-check", "warm-check"):
        expect(invoke(name, ["check", "--json", *inputs]) == [], "unexpected check diagnostic")
    for name in ("cold-verify", "warm-verify"):
        verified = invoke(name, ["verify", "--strict", "--json", "--cache-dir", "proofs", *inputs])
        check_proof(verified)
        counters[name] = {k: verified[k] for k in ("disk_proof_hits", "disk_proof_writes")}

    app = directory / ("app.exe" if os.name == "nt" else "app")
    for name in ("clean-build", "unchanged-rebuild"):
        built = invoke(name, ["build", "--bin", "--backend", backend, "--json", "--cache-dir",
                              "objects", "-o", app.name, *inputs])
        counters[name] = {k: built[k] for k in ("object_cache_hit", "disk_proof_hits")}
        stdout = subprocess.check_output([app], cwd=directory, env=env, text=True)
        expect(stdout == expected, f"{name}: wrong program output {stdout!r}")
    output, phases["runtime"] = sample([app], directory, env)
    commands["runtime"] = [app.name]
    expect(output == expected, f"wrong runtime output {output!r}")
    # The release linker can strip or dead-strip symbols. Inspect compiler exports before linking.
    nm = shutil.which("llvm-nm") or shutil.which("nm")
    exports = None
    if nm:
        obj = directory / "namespace-abi.o"
        subprocess.run([binary, "build", "--backend", backend, "-o", obj, *inputs],
                       cwd=directory, env=env, capture_output=True, check=True)
        symbols = {s.split()[-1].removeprefix("_") for s in command_version([nm, "-g", obj]).splitlines()
                   if len(s.split()) >= 3}
        exports = sorted(symbols.intersection(set(WORKFLOW_EXPORTS) | set(MODULE_EXPORTS)))
        expect(exports in (WORKFLOW_EXPORTS, MODULE_EXPORTS), "missing object symbols")
    artifact = {"sections": run.elf_sections(app), "stripped_bytes": run.stripped_size(app, directory),
                "exports": exports, "exports_from": "object" if nm else None}

    test_args = ["test", "--backend", backend, "--json", *inputs, "main.spec.tr"]
    edits = {}
    for edit in ("body", "import", "contract", "unrelated"):
        files, answer = workflow(edit)
        changes = {p: src for p, src in files.items() if original[p] != src}
        name = "edit-" + edit
        shutil.copytree(directory / "proofs", directory / f"proofs-{edit}")
        write_sources(directory, changes)
        edited_at = time.time_ns()
        monotonic = time.monotonic_ns()
        result = invoke(name, test_args)
        elapsed = time.monotonic_ns() - monotonic
        clock_elapsed = time.time_ns() - edited_at
        expect(abs(clock_elapsed - elapsed) < 5_000_000, "wall clock stepped during edit trial")
        expect(result["ok"] and result["passed"] == 1 and result["failed"] == 0, "edited test did not pass")
        test, = result["tests"]
        expect(test["name"] in ("observes_value", MODULE_PREFIX + "test__observes_value") and test["status"] == "pass", "wrong edited test")
        secs, nanos, actual = test["stdout"].splitlines()
        expect(actual + "\n" == answer, f"{name}: wrong edited output {actual}")
        first_ns = int(secs) * 10**9 + int(nanos) - edited_at
        expect(0 < first_ns <= clock_elapsed, "test timestamp outside trial")
        phases[name]["first_test_ms"] = first_ns / 1e6
        verified = invoke("verify-" + edit, ["verify", "--strict", "--json", "--cache-dir",
                                             f"proofs-{edit}", *inputs])
        check_proof(verified)
        counters["verify-" + edit] = {k: verified[k] for k in ("disk_proof_hits", "disk_proof_writes")}
        edits[edit] = {"input_sha256": digest(files), "output": actual + "\n"}
        write_sources(directory, {p: original[p] for p in changes})
    return dict(phases=phases, commands=commands, counters=counters, artifact=artifact,
                edits=edits, output=output, input_sha256=digest(original))


def matrix(side, directory, backend, modules, depth, layout):
    _, _, files, inputs, expected = next(namespaces.fanout(modules, depth, SEED, [layout]))
    write_sources(directory, files)
    binary, env, _ = side
    phases, commands = {}, {}
    for name in ("cold-check", "warm-check"):
        commands[name] = ["check", "--json", *inputs]
        raw, phases[name] = sample([binary, *commands[name]], directory, env)
        expect(json.loads(raw) == [], f"unexpected diagnostic: {raw}")
    # A passing check alone cannot establish output equivalence.
    output = subprocess.check_output([binary, "run", "--backend", backend, *inputs],
                                     cwd=directory, env=env, text=True, timeout=600)
    expect(output == expected["stdout"], f"wrong fanout checksum {output!r}")
    return dict(phases=phases, commands=commands, output=output, input_sha256=digest(files))


def load_only(side, directory, modules, depth):
    cli, env, _ = side
    _, _, files, inputs, _ = next(namespaces.fanout(modules, depth, SEED, ["unique"]))
    write_sources(directory, files)
    (directory / "inputs").write_bytes(("\n".join(inputs) + "\n").encode())
    probe = cli.parent / "examples" / ("namespace_load" + cli.suffix)
    output, metrics = sample([probe, "inputs"], directory, env)
    count, ns = map(int, output.split())
    expect(count == len(files) and ns > 0, "incomplete module load")
    metrics["load_ms"] = ns / 1e6
    return dict(phases={"cold-load": metrics}, commands={"cold-load": ["namespace_load", "inputs"]},
                loaded_units=count, output=f"{count}\n", input_sha256=digest(files))


def compare(report):
    meta = report["meta"]
    for lane in ("base", "candidate"):
        side = report[lane]
        expect(side["configuration"] == meta, f"{lane}: incompatible host, flags or capture parameters")
        expect(side["version"].endswith("+" + side["commit"]) and len(side["commit"]) == 40,
               f"{lane}: invalid compiler revision")
        digests = ["cli", "rt", "std", "lock"]
        if meta.get("load_only"):
            digests.extend(["loader", "loader_source"])
        for key in digests:
            expect(len(side[key]) == 64 and all(c in "0123456789abcdef" for c in side[key]),
                   f"{lane}: invalid {key} digest")
    expect(report["schema"] == 1 and meta["pairs"] > 0, "invalid report header")
    if meta.get("load_only"):
        expect(report["base"]["loader_source"] == report["candidate"]["loader_source"],
               "incompatible loader probes")
        expect("workflow" not in report["cases"] and meta["base_layout"] == "unique" and not meta["repeated"],
               "invalid loader workload")
    expect(meta["aa"] is False or report["base"] == report["candidate"], "mismatched A/A artifacts")
    decisions = {}
    for case, trials in report["cases"].items():
        expect(len(trials) == meta["pairs"], f"{case}: incomplete pairs")
        series = {}
        if case == "workflow":
            files, oracle = workflow(explicit=meta.get("explicit_imports", False), paired_test=meta.get("paired_test", False))
            hashes = [digest(files)] * 2
        else:
            modules, depth = map(int, case.split("/"))
            layouts = [meta["base_layout"], "nested" if meta["repeated"] else meta["base_layout"]]
            workloads = list(namespaces.fanout(modules, depth, SEED, layouts))
            oracle = workloads[0][4]["stdout"]
            hashes = [digest(w[2]) for w in workloads]
        required = {"cold-check", "warm-check"}
        if meta.get("load_only"):
            required = {"cold-load"}
            oracle = f"{modules + 1}\n"
        if case == "workflow":
            required.update(("cold-verify", "warm-verify", "clean-build", "unchanged-rebuild", "runtime"))
            required.update(f"{op}-{edit}" for op in ("edit", "verify")
                            for edit in ("body", "import", "contract", "unrelated"))
        for i, pair in enumerate(trials):
            expect(pair["order"] == (["base", "candidate"] if i % 2 == 0 else ["candidate", "base"]),
                   f"{case}: invalid pairing")
            a, b = pair["base"], pair["candidate"]
            for sample_, expected_hash in zip((a, b), hashes):
                expect(set(sample_["phases"]) == required and set(sample_["commands"]) == required,
                       f"{case}: missing phases")
                expect(sample_["output"] == oracle and sample_["input_sha256"] == expected_hash,
                       f"{case}: incorrect output or input provenance")
                if meta.get("load_only"):
                    expect(sample_["loaded_units"] == modules + 1, "incomplete module load")
                if case == "workflow":
                    exports = sample_["artifact"]["exports"]
                    expect(exports is None or exports in (WORKFLOW_EXPORTS, MODULE_EXPORTS), "incorrect program exports")
                    for edit in ("body", "import", "contract", "unrelated"):
                        changed, answer = workflow(edit, explicit=meta.get("explicit_imports", False), paired_test=meta.get("paired_test", False))
                        expect(sample_["edits"][edit] == {"input_sha256": digest(changed), "output": answer},
                               f"{case}: incorrect {edit} trial")
            if case != "workflow":
                for row, workload in zip((a, b), workloads):
                    args = ["namespace_load", "inputs"] if meta.get("load_only") else ["check", "--json", *workload[3]]
                    expect(all(cmd == args for cmd in row["commands"].values()),
                           f"{case}: incompatible matrix inputs")
            expect((a["commands"] == b["commands"] or (case != "workflow" and meta["repeated"]))
                   and a["phases"].keys() == b["phases"].keys(),
                   f"{case}: incompatible commands")
            if case == "workflow":
                for phase in ("clean-build", "unchanged-rebuild"):
                    expect(a["counters"][phase]["object_cache_hit"] == b["counters"][phase]["object_cache_hit"],
                           f"{case}: incompatible object cache states")
                expect(a["artifact"]["exports"] == b["artifact"]["exports"], "different entry symbols")
            for phase, metrics in a["phases"].items():
                fields = {"wall_ms", "maxrss_kib"}
                if phase == "cold-load":
                    fields.add("load_ms")
                if phase.startswith("edit-"):
                    fields.add("first_test_ms")
                expect(set(metrics) == fields, f"{phase}: incomplete sample")
                expect(metrics.keys() == b["phases"][phase].keys(), "incompatible metrics")
                for metric, base in metrics.items():
                    cand = b["phases"][phase][metric]
                    expect(all(math.isfinite(v) and v >= 0 for v in (base, cand)), "invalid measurement")
                    left, right = series.setdefault((phase, metric), ([], []))
                    left.append(base)
                    right.append(cand)
        if case == "workflow":
            if any(t["base"]["artifact"]["exports"] is None for t in trials):
                decisions["workflow/binary/exports"] = {"status": "unsupported", "reason": "nm unavailable"}
            left, right = ([trial[lane]["artifact"]["stripped_bytes"] for trial in trials]
                           for lane in ("base", "candidate"))
            series[("binary", "stripped_bytes")] = (left, right)
            a, b = trials[0]["base"]["artifact"], trials[0]["candidate"]["artifact"]
            if a["sections"] != b["sections"]:
                decisions["workflow/binary/sections"] = {"status": "size-change", "base": a["sections"],
                                                         "candidate": b["sections"]}
        for (phase, metric), (left, right) in series.items():
            key = f"{case}/{phase}/{metric}"
            if min(left + right) <= 0:
                decisions[key] = {"status": "unsupported", "reason": "counter is zero or unavailable"}
                continue
            median = concurrency.paired_delta_ci95(left, right)
            p95 = concurrency.paired_delta_ci95(left, right, stat="p95")
            limit = 5 if metric == "maxrss_kib" else 2
            if meta["pairs"] < 30 or meta["warmups"] < 2:
                status = "smoke"
            elif median["ci95_low_pct"] > 0 or p95["ci95_low_pct"] > 0:
                status = "noise" if meta["aa"] else "regression"
            elif median["ci95_high_pct"] > limit or p95["ci95_high_pct"] > 5:
                status = "inconclusive"
            else:
                status = "pass"
            decisions[key] = dict(status=status, median=median, p95=p95)
            if phase == "runtime" and metric == "wall_ms":
                decisions[key]["executions_per_second"] = {"base": 1000 / median["base"], "candidate": 1000 / median["cand"]}
            if metric == "first_test_ms":
                decisions[key]["candidate_within_100ms"] = median["cand"] <= 100
    expect(bool(decisions), "empty comparison")
    return decisions


def capture(args):
    sides = {name: toolchain(root, args.profile) for name, root in (
        ("base", args.base_root), ("candidate", args.candidate_root))}
    if args.load_only:
        expect(args.base_layout == "unique" and not args.repeated, "loader probe requires explicit unique-name inputs")
        for name, root in (("base", args.base_root), ("candidate", args.candidate_root)):
            cli, _, side = sides[name]
            side["loader"] = run.sha256_file(cli.parent / "examples" / ("namespace_load" + cli.suffix))
            side["loader_source"] = run.sha256_file(root / "crates/trout-db/examples/namespace_load.rs")
    meta = dict(explicit_imports=True, paired_test=True, host=concurrency.host_info(), rss_source=run.rss_source(), profile=args.profile,
                backend=args.backend, pairs=args.pairs, warmups=args.warmups, aa=args.aa,
                repeated=args.repeated, base_layout=args.base_layout, load_only=args.load_only, seed=SEED, rustc=command_version(["rustc", "-Vv"]),
                cc=command_version([os.environ.get("TROUT_CC", "clang"), "--version"]),
                linker=linker_version(), target=f"{platform.machine()}-{sys.platform}-native",
                build_commands=["cargo build --locked " + ("--release " if args.profile == "release" else "") + "-p trout-cli",
                                "cargo build --locked " + ("--profile runtime " if args.profile == "release" else "") + "-p trout-rt-abi"],
                cache="fresh work directory per lane and trial; OS page cache retained")
    if args.load_only:
        meta["build_commands"].append("cargo build --locked " + ("--release " if args.profile == "release" else "")
                                      + "-p trout-db --example namespace_load")
    report = dict(schema=1, meta=meta, cases={}, unsupported=[
        "internal symbol lookup and proof invalidation counters"],
        **{name: {**side[2], "configuration": meta} for name, side in sides.items()})
    expect(not args.aa or (not args.repeated and report["base"] == report["candidate"]),
           "A/A requires identical artifacts and layout")
    cases = ["workflow"] if not (args.matrix or args.load_only) else [f"{m}/{d}" for m, d in
             itertools.product(args.modules, args.depths)]
    for case in cases:
        trials = report["cases"][case] = []
        for i in range(-args.warmups, args.pairs):
            order = ["base", "candidate"] if i % 2 == 0 else ["candidate", "base"]
            pair = {"order": order}
            for lane in order:
                with tempfile.TemporaryDirectory(prefix="ns-bench-") as tmp:
                    directory = Path(tmp).resolve()
                    if case == "workflow":
                        result = lifecycle(sides[lane], directory, args.backend)
                    else:
                        m, d = map(int, case.split("/"))
                        layout = "nested" if lane == "candidate" and args.repeated else args.base_layout
                        result = (load_only(sides[lane], directory, m, d) if args.load_only
                                  else matrix(sides[lane], directory, args.backend, m, d, layout))
                    pair[lane] = result
            if i >= 0:
                trials.append(pair)
        print(f"captured {case}", file=sys.stderr)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    ab = sub.add_parser("ab")
    for name in ("base", "candidate"):
        ab.add_argument(f"--{name}-root", type=Path, required=True)
    ab.add_argument("--aa", action="store_true")
    ab.add_argument("--backend", choices=["cranelift", "llvm"], default="cranelift")
    ab.add_argument("--profile", choices=["release", "debug"], default="release")
    ab.add_argument("--matrix", action="store_true")
    ab.add_argument("--load-only", action="store_true", help="measure fresh-process database loading on the scale matrix")
    ab.add_argument("--base-layout", choices=["flat", "unique"], default="unique")
    ab.add_argument("--repeated", action="store_true", help="candidate uses file-module fanout")
    ab.add_argument("--modules", type=int, nargs="+", choices=[1, 10, 100, 1000], default=[1, 10, 100, 1000])
    ab.add_argument("--depths", type=int, nargs="+", choices=[1, 4, 16], default=[1, 4, 16])
    ab.add_argument("--pairs", type=int, default=30)
    ab.add_argument("--warmups", type=int, default=2)
    ab.add_argument("--out", required=True, type=Path)
    sub.add_parser("compare").add_argument("report", type=Path)
    args = parser.parse_args()
    if args.action == "ab":
        expect(args.pairs > 0 and args.warmups >= 0, "invalid sample count")
        report = capture(args)
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(report, separators=(",", ":")) + "\n")
    else:
        if args.report.suffix == ".gz":
            with gzip.open(args.report, "rt", encoding="utf-8") as stream:
                report = json.load(stream)
        else:
            report = json.loads(args.report.read_text())
    decisions = compare(report)
    print(json.dumps(decisions, indent=2))
    statuses = {v["status"] for v in decisions.values()}
    unresolved = statuses & {"inconclusive", "noise"}
    if report["meta"]["pairs"] >= 30 and report["meta"]["warmups"] >= 2:
        unresolved |= statuses & {"unsupported"}
    return 1 if statuses & {"regression", "size-change"} else 2 if unresolved else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (KeyError, ValueError, OSError, subprocess.SubprocessError) as exc:
        sys.exit(f"invalid benchmark: {exc}")
