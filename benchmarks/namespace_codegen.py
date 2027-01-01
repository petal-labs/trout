#!/usr/bin/env python3
"""Compare #393's response fixture and control from MIR through linked artifacts."""
import argparse
import gzip
import hashlib
import json
import os
import platform
import re
import subprocess
import tempfile
from pathlib import Path

import describe_bench
import namespaces
import run

EXPECTED = "42\n43\n7\n11\n"
PROFILES = ("cranelift", "llvm", "wasm32-unknown-unknown", "wasm32-wasip1")
WASM = """const fs = require("fs");
const module_ = new WebAssembly.Module(fs.readFileSync("app"));
if (process.argv[1] === "exports") {
  console.log(JSON.stringify(WebAssembly.Module.exports(module_).map(e => e.name).sort()));
} else if (process.argv[1].endsWith("wasip1")) {
  const wasi = new (require("node:wasi").WASI)({version: "preview1"});
  wasi.start(new WebAssembly.Instance(module_, {wasi_snapshot_preview1: wasi.wasiImport}));
} else {
  new WebAssembly.Instance(module_, {trout: {print_i64: x => console.log(String(x))}}).exports.main();
}
"""


def measured(args, cwd, env):
    row = describe_bench.measure_command(list(map(str, args)), cwd=cwd, env=env)
    if row["returncode"]:
        raise ValueError(f"{args}: {row['stderr']} {row['stdout']}")
    metrics = {key: row[key] for key in ("wall_ms", "maxrss_kib")}
    trace = re.search(r"codegen-phases (.*)", row["stderr"])
    if trace:
        metrics.update({k: int(v) for k, v in (field.split("=") for field in trace[1].split())})
    return row["stdout"], metrics


def inspect(cwd, env, binary, flags, entry, profile):
    obj = cwd / "inspect.o"
    subprocess.run([binary, "build", *flags, "--lto=off", "-o", obj, entry],
                   env=env, cwd=cwd, check=True, capture_output=True)
    disasm = subprocess.check_output(["llvm-objdump", "-dr", obj], text=True)
    calls = [line.split(":", 1)[-1].strip() for line in disasm.splitlines()
             if re.search(r"\b(callq?|call_indirect)\b|\bR_\w+.*trout", line)]
    if profile.startswith("wasm"):
        sections = subprocess.check_output(["llvm-size", "-A", "app"], cwd=cwd, text=True)
        exports = json.loads(subprocess.check_output(["node", "-e", WASM, "exports"], cwd=cwd))
        subprocess.run(["llvm-strip", "-o", "stripped", "app"], cwd=cwd, check=True)
        size = (cwd / "stripped").stat().st_size
    else:
        sections = run.elf_sections(cwd / "app")
        exports = sorted(line.split()[-1] for line in subprocess.check_output(
            ["llvm-nm", "-g", "--defined-only", obj], text=True).splitlines() if line.strip())
        size = run.stripped_size(cwd / "app", cwd)
    return dict(sections=sections, exports=exports, stripped_bytes=size, calls=calls)


def trial(directory, binary, probe, profile, flat, tools, first, check_reorder):
    files = namespaces.responses(("json", "html"), flat)
    for name, source in files.items():
        target = directory / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(source)
    entry = "main.tr" if flat else "src/main.tr"
    env = {**os.environ, "TROUT_TRACE_CODEGEN_PHASES": "1", "TROUT_CACHE_DIR": str(directory / "user-cache")}
    flags = ["--backend", profile] if profile in ("llvm", "cranelift") else [
        "--target", profile, "--runtime-archive", str(tools / profile / "lib/libtrout_rt.a")]
    if profile != "cranelift":
        flags.append("--release")
    if profile == "wasm32-wasip1":
        env["TROUT_SYSROOT_WASM32_WASIP1"] = str(tools / profile)
    row = {}
    if probe and profile == "cranelift":
        out, row["mir"] = measured([probe, entry], directory, env)
        timing, stdout = out.split("\n", 1)
        if stdout != EXPECTED:
            raise ValueError(f"MIR output {stdout!r}")
        row["mir"].update(zip(("lowering_ns", "run_ns", "steps"), map(int, timing.split()), strict=True))
    for phase in ("clean", "warm"):
        out, row[phase] = measured([binary, "build", *flags, "--bin", "-o", "app",
                                    "--cache-dir", "objects", "--json", entry], directory, env)
        build = json.loads(out)
        if build["object_cache_hit"] != (phase == "warm"):
            raise ValueError(f"Unexpected object cache result: {build}")
        row[phase].update({k: build[k] for k in ("object_cache_hit", "compile_us", "size_bytes")})
    cmd = ["node", "--no-warnings", "-e", WASM, profile] if profile.startswith("wasm") else ["./app"]
    out, row["runtime"] = measured(cmd, directory, env)
    if out != EXPECTED:
        raise ValueError(f"{profile}: output {out!r}")
    if first and check_reorder and not flat:
        for name, source in namespaces.responses(("html", "json"), flat).items():
            (directory / name).write_text(source)
        out, _ = measured([binary, "build", *flags, "--bin", "-o", "app", "--cache-dir",
                           "objects", "--json", entry], directory, env)
        row["reordered_cache_hit"] = json.loads(out)["object_cache_hit"]
        output, _ = measured(cmd, directory, env)
        if not row["reordered_cache_hit"] or output != EXPECTED:
            raise ValueError(f"Reordered imports changed the artifact for {profile}: {out}")
    if first:
        row["artifact"] = inspect(directory, env, binary, flags, entry, profile)
    return row


def toolchain_inputs():
    std = Path(os.environ["TROUT_STD_PATH"])
    std_files = {str(p.relative_to(std)): run.sha256_file(p) for p in sorted(std.rglob("*.tr"))}
    if not std_files:
        raise ValueError(f"No standard library modules in {std}")
    return {
        "std_sha256": hashlib.sha256(json.dumps(std_files, sort_keys=True).encode()).hexdigest(),
        "tools": {tool: subprocess.check_output([tool, "--version"], text=True).splitlines()[0]
                  for tool in ("rustc", "clang", "node")},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("parent", "candidate", "mir-probe", "target-runtimes", "out"):
        parser.add_argument("--" + arg, required=True, type=Path)
    parser.add_argument("--parent-mir-probe", type=Path)
    parser.add_argument("--pairs", type=int, default=30)
    parser.add_argument("--warmups", type=int, default=2)
    args = parser.parse_args()
    binaries = {side: getattr(args, side).resolve(strict=True) for side in ("parent", "candidate")}
    report = dict(versions={k: subprocess.check_output([v, "--version"], text=True).strip()
                            for k, v in binaries.items()}, pairs=args.pairs, warmups=args.warmups, cases={})
    probes = {"parent": args.parent_mir_probe, "candidate": args.mir_probe}
    archives = {"native": Path(os.environ["TROUT_RT_ARCHIVE"])}
    archives.update({p: args.target_runtimes / p / "lib/libtrout_rt.a" for p in PROFILES[2:]})
    files = {**binaries, **archives, **{k + "_mir": v for k, v in probes.items() if v}}
    report["sha256"] = {k: run.sha256_file(v) for k, v in files.items()}
    report.update(toolchain_inputs())
    report["platform"] = platform.platform()
    report["cpu_affinity"] = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None
    report["fixtures_sha256"] = {name: {k: hashlib.sha256(v.encode()).hexdigest()
                                       for k, v in namespaces.responses(("json", "html"), flat).items()}
                                  for name, flat in (("control", True), ("collision", False))}
    for profile in PROFILES:
        for flat in (True, False):
            case = profile + ("/control" if flat else "/collision")
            rows = report["cases"][case] = []
            for i in range(-args.warmups, args.pairs):
                pair = {}
                for side in (("parent", "candidate") if i % 2 == 0 else ("candidate", "parent")):
                    with tempfile.TemporaryDirectory() as tmp:
                        probe = probes[side].resolve() if probes[side] else None
                        pair[side] = trial(Path(tmp), binaries[side], probe, profile, flat,
                                           args.target_runtimes.resolve(), i == 0, side == "candidate")
                if i >= 0:
                    rows.append(pair)
            print(case, flush=True)
            with gzip.open(args.out, "wt") as stream:
                json.dump(report, stream, separators=(",", ":"))


if __name__ == "__main__":
    main()
