#!/usr/bin/env python3
"""Collect native compiler/program/async samples and an alternating same-revision noise check."""
from __future__ import annotations

import argparse
from collections.abc import Iterator
import datetime
import json
import os
from pathlib import Path
import sys
import tempfile

import concurrency as conc
import run

# Checked independently of the first backend. Each edit changes one source line.
CASES = {
    "noop": ("    0", "    1 - 1", "", ""),
    "hello": ("hello world", "hello trout", "hello world", "hello trout"),
    "sieve": ("println(acc)", "println(acc + 1)", "7446659999965", "7446659999966"),
    "matmul_f64": ("println(acc)", "println(acc + 1)", "14171258424", "14171258425"),
    "json_parse": ("println(acc)", "println(acc + 1)", "830264000", "830264001"),
}
ASYNC = ["spawn_completions", "channel_pingpong_cap1", "timers_loop",
         "idle_loopback_sockets", "http_loopback_serial"]


def measure(cmd: list[str], env: dict) -> tuple[dict, str]:
    rc, out, elapsed, rss, user, system = run.run_timed_child_rusage(cmd, cwd=run.REPO, env=env)
    return {
        "wall_ms": elapsed * 1000,
        "cpu_user_ms": user,
        "cpu_sys_ms": system,
        "maxrss_kib": rss,
        "exit_code": rc,
    }, out


def compiler_case(toolchain: dict, profile: str, name: str, scratch: Path) -> dict:
    scratch.mkdir()
    source = scratch / f"{name}.tr"
    text = (run.ROOT / "trout" / source.name).read_text(encoding="utf-8")
    old, new, expected, edited = CASES[name]
    if text.count(old) != 1:
        raise RuntimeError(f"missing or ambiguous edit point for {source.name}")
    source.write_text(text, encoding="utf-8")
    exe = scratch / run.executable(name)
    cache = scratch / "cache"
    cmd = [*conc.trout_command(toolchain, profile, "build"), "--bin", "--json",
           "--cache-dir", str(cache), "-o", str(exe), str(source)]
    phases = {}
    for phase in ("cold", "unchanged", "edited"):
        if phase == "edited":
            source.write_text(text.replace(old, new), encoding="utf-8")
            expected = edited
        trace = scratch / f"{phase}.jsonl"
        env = dict(os.environ, TROUT_CACHE_DIR=str(cache), TROUT_LINK_TRACE=str(trace))
        compiler, output = measure(cmd, env)
        report = json.loads(output)
        if (report["object_cache_hit"] != (phase == "unchanged")
                or report["backend"] != ("cranelift" if profile == "dev" else "llvm")
                or report["lto"] != ("thin" if profile == "thin" else "off")
                or report["size_bytes"] != exe.stat().st_size):
            raise RuntimeError(f"inconsistent {name}/{profile}/{phase} build: {report}")
        if sys.platform == "win32":
            link = json.loads(trace.read_bytes())
            if (not Path(link["linker"]).samefile(toolchain["linker"])
                    or ("/opt:lldlto=3" in [arg.lower() for arg in link["args"]]) != (profile == "thin")):
                raise RuntimeError(f"unexpected linker invocation: {link}")
            compiler["link"] = link
        program, stdout = measure([str(exe)], env)
        if stdout != expected:
            raise RuntimeError(f"{name}/{profile}/{phase}: expected {expected!r}, got {stdout!r}")
        phases[phase] = {
            "compiler": compiler,
            "build": report,
            "program": program,
            "checksum": stdout,
            "raw_bytes": exe.stat().st_size,
            "stripped_bytes": run.stripped_size(exe, scratch),
        }
    return phases


def sample(toolchain: dict, profile: str, tier: str) -> dict:
    # Nothing in one lane (including proof/object caches) is reused by the other lane.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        cases = {name: compiler_case(toolchain, profile, name, root / name) for name in CASES}
        report = conc.run_suite(
            toolchain=toolchain, profile=profile, tier=tier, runs=1, warmup=0,
            telemetry_enabled=False, seed=42, workers=1, selected=ASYNC,
            cache_root=root / "async-cache", scratch=root / "async", include_controls=False,
            references=[], command_argv=sys.argv,
        )
        for name in ASYNC:
            item = report["workloads"][name]
            correctness = item.get("correctness", {})
            if (item["status"] != "ok" or not correctness.get("verified")
                    or correctness["checksum"] != correctness["expected_checksum"]
                    or correctness.get("client_errors") or correctness.get("server_errors")
                    or "maxrss_kib" not in item["metrics"]):
                raise RuntimeError(f"{name} failed verification or lacks counters: {item}")
        return {"cases": cases, "async": report["workloads"]}


def observations(trial: dict) -> Iterator[tuple[str, float]]:
    for name, phases in trial["cases"].items():
        for phase, result in phases.items():
            for child in ("compiler", "program"):
                yield f"{name}/{phase}/{child}", result[child]["wall_ms"]
    for name in ASYNC:
        metrics = trial["async"][name]["metrics"]
        yield f"{name}/runtime", metrics["wall_ms"]["samples"][0]
        if "client_latency_us" in metrics:
            yield f"{name}/service_p99_us", metrics["client_latency_us"]["p99"]


def noise(pairs: list[dict]) -> dict:
    samples = {}
    for pair in pairs:
        for lane in ("A", "B"):
            for key, value in observations(pair[lane]):
                samples.setdefault(key, {"A": [], "B": []})[lane].append(value)
    summary = {}
    for key, lanes in samples.items():
        a, b = lanes["A"], lanes["B"]
        summary[key] = {
            "unit": "us" if key.endswith("_us") else "ms",
            "A": conc.summarize_samples(a), "B": conc.summarize_samples(b),
        }
        if len(pairs) >= 30:
            summary[key]["paired_delta"] = {
                stat: conc.paired_delta_ci95(a, b, stat=stat) for stat in ("median", "p95", "p99")
            }
    return summary


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--controlled", action="store_true", help="2 warmup pairs then 30 measured pairs on dedicated Windows hardware")
    args = parser.parse_args()
    tc = conc.resolve_toolchain(None, None, strict_toolchain=True)
    if sys.platform == "win32" and not tc.get("trout_rt_sha256"):
        parser.error("build the runtime profile or set TROUT_RT_ARCHIVE to the pinned trout_rt.lib")
    if args.controlled:
        if sys.platform != "win32":
            parser.error("a controlled capture requires a native Windows CLI and runtime archive")
        problems = run.windows_host.compatibility(tc, tc)
        if problems:
            parser.error(", ".join(problems))
    warmups, count, tier = (2, 30, "standard") if args.controlled else (0, 1, "smoke")
    report = {
        "schema_version": 1,
        "timestamp_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "purpose": "same-revision noise" if args.controlled else "correctness smoke only",
        "git": conc.git_info(), "host": conc.host_info(), "toolchain": tc,
        "command": sys.argv, "warmup_pairs": warmups, "measured_pairs": count,
        "async_tier": tier, "profiles": {},
    }
    checksums = {}
    for profile, flags in conc.PROFILE_FLAGS.items():
        pairs = []
        for index in range(-warmups, count):
            pair = {}
            for lane in ("AB" if index % 2 == 0 else "BA"):
                print(f"{profile} pair {index + 1}/{count} lane {lane}", flush=True)
                trial = sample(tc, profile, tier)
                for name in ASYNC:
                    checksum = trial["async"][name]["correctness"]["checksum"]
                    if checksums.setdefault(name, checksum) != checksum:
                        raise RuntimeError(f"{name}: checksum mismatch across lanes or backends")
                pair[lane] = trial
            if index >= 0:
                pairs.append(pair)
        report["profiles"][profile] = {"flags": flags, "pairs": pairs, "noise": noise(pairs)}
    args.out.parent.mkdir(exist_ok=True, parents=True)
    args.out.write_text(json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    print(f"Verified {len(CASES)} compiler/runtime and {len(ASYNC)} async cases in each mode: {args.out}")


if __name__ == "__main__":
    main()
