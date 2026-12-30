#!/usr/bin/env python3
"""Paired f64 `std::math` benchmark and regression driver (Epic #280 / #282).

Reuses the measurement, statistics and gate primitives from `describe_bench.py` and
`concurrency.py`; this file only adds the math workloads, std-tree binding checks and the
per-case comparator.

Modes:
  smoke    one binary, tiny inputs, plumbing + result checks, no timing assertions (hosted CI)
  capture  one binary + std tree, full sample set
  ab       two (binary, runtime, std) sides, alternating AB/BA paired trials; writes base.json,
           cand.json and comparison.json. `--aa` demands identical sides (noise measurement).
  compare  re-evaluate two saved reports

Each side binds its own std tree via TROUT_STD_PATH. Before measuring, a probe overlay proves the
compiler really loads that tree, so a candidate math library can never silently be the baseline's.

Examples:
  python3 benchmarks/math_f64.py smoke --trout-bin target/release/trout --std std
  python3 benchmarks/math_f64.py ab --aa --suite controlled --trout-bin target/release/trout \\
      --std std --out-dir target/benchmarks/math-aa
  python3 benchmarks/math_f64.py ab --suite controlled \\
      --base-trout /pre/trout --base-rt /pre/libtrout_rt.a --base-std /pre/std \\
      --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a --cand-std std \\
      --out-dir target/benchmarks/math-ab --allow-output-change powi,powf

Exit codes: 0 pass, 1 regression, 2 invalid (provenance/output/missing), 3 inconclusive.
"""
from __future__ import annotations

import argparse
import fractions
import hashlib
import json
import math
import os
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

import concurrency as conc  # noqa: E402
import describe_bench as db  # noqa: E402
import run as bench_run  # noqa: E402

SCHEMA = "trout-math-f64-bench"
SCHEMA_VERSION = 1
MASK64 = (1 << 64) - 1

SUITES: dict[str, dict[str, Any]] = {
    "smoke": {"pairs": 2, "warmup": 0, "iters": 2_000, "min_samples": 2},
    "controlled": {"pairs": 30, "warmup": 2, "iters": 2_000_000, "min_samples": 30},
}

BACKENDS: dict[str, list[str]] = {
    "cranelift": ["--backend", "cranelift"],
    "llvm": ["--release"],
    "thinlto": ["--release", "--lto=thin"],
}

CONTROLS = ["noop", "sieve", "matmul_f64", "json_parse"]

PRELUDE = """use std::math

fn exc_x(k: i64) -> f64 {
    let m = k % 8
    if m == 0 { return 0.0 }
    if m == 1 { return 0.0 - 0.0 }
    if m == 2 { return math::INFINITY }
    if m == 3 { return math::NEG_INFINITY }
    if m == 4 { return math::NAN }
    if m == 5 { return 0.0 - 1.0 }
    if m == 6 { return 1.0 }
    2.0
}

fn frexp_mix(x: f64) -> f64 {
    let (f, e) = math::frexp(x)
    f + (e as f64)
}

fn pair_sum(x: f64) -> f64 {
    let (s, c) = math::sin_cos(x)
    s + c
}

fn exc_y(k: i64) -> f64 {
    let m = (k / 8) % 8
    if m == 0 { return 0.0 }
    if m == 1 { return 0.5 }
    if m == 2 { return math::INFINITY }
    if m == 3 { return math::NEG_INFINITY }
    if m == 4 { return math::NAN }
    if m == 5 { return 0.0 - 3.0 }
    if m == 6 { return 2.0 }
    1.0
}
"""


class Workload:
    """`expr` is Trout over `u` (f64 in [0,1)) and `k` (non-negative i64); `ref` is an optional
    exact Python model used for result validation outside the timed region."""

    def __init__(self, name: str, family: str, expr: str, ref=None, needs_prelude: bool = False):
        self.name, self.family, self.expr, self.ref, self.needs_prelude = name, family, expr, ref, needs_prelude


def _fma(a: float, b: float, c: float) -> float:
    return float(fractions.Fraction(a) * fractions.Fraction(b) + fractions.Fraction(c))


WORKLOADS: list[Workload] = [
    Workload("control_loop", "control", "u", lambda u, k: u),
    Workload("powi_small_pos", "powi", "math::powi(0.9 + 0.2 * u, k % 8 + 1)"),
    Workload("powi_negative", "powi", "math::powi(0.9 + 0.2 * u, 0 - (k % 8 + 1))"),
    Workload("powi_large", "powi", "math::powi(0.99 + 0.02 * u, k % 400 - 200)"),
    Workload("powi_odd_even", "powi", "math::powi(0.0 - (0.8 + 0.4 * u), k % 33)"),
    Workload("powi_extreme_max", "powi", "math::powi(1.0 + 0.0001 * u, i64::MAX - k % 4)"),
    Workload("powi_extreme_min", "powi", "math::powi(1.0 + 0.0001 * u, i64::MIN + k % 4)"),
    Workload("powf_integral", "powf", "math::powf(0.5 + 2.0 * u, ((k % 21) - 10) as f64)"),
    Workload("powf_fractional", "powf", "math::powf(0.5 + 2.0 * u, 0.25 + 3.0 * u)"),
    Workload("powf_near_one", "powf", "math::powf(1.0 + 1.0e-9 * u, 1000.0 * u)"),
    Workload("powf_large", "powf", "math::powf(1.0e150 * (1.0 + u), 1.0 + u)"),
    Workload("powf_subnormal", "powf", "math::powf(1.0e-103 * (1.0 + u), 3.0 + u)"),
    Workload("powf_exceptional", "powf", "math::powf(exc_x(k), exc_y(k))", needs_prelude=True),
    Workload("powf_mixed", "powf", "math::powf(0.1 + 9.9 * u, ((k % 41) as f64) * 0.25 - 5.0)"),
    Workload("sincos_pair_tiny", "trig", "pair_sum(1.0e-9 * u)", needs_prelude=True),
    Workload("sincos_sep_tiny", "trig", "math::sin(1.0e-9 * u) + math::cos(1.0e-9 * u)"),
    Workload("sincos_pair_common", "trig", "pair_sum(40.0 * u - 20.0)", needs_prelude=True),
    Workload("sincos_sep_common", "trig", "math::sin(40.0 * u - 20.0) + math::cos(40.0 * u - 20.0)"),
    Workload("sincos_pair_huge", "trig", "pair_sum(1.0e22 * (1.0 + u))", needs_prelude=True),
    Workload("sincos_sep_huge", "trig", "math::sin(1.0e22 * (1.0 + u)) + math::cos(1.0e22 * (1.0 + u))"),
    Workload("sincos_pair_mixed", "trig", "pair_sum(math::ldexp(u - 0.5, (k % 40) * 3 - 20))", needs_prelude=True),
    Workload("sincos_sep_mixed", "trig", "math::sin(math::ldexp(u - 0.5, (k % 40) * 3 - 20)) + math::cos(math::ldexp(u - 0.5, (k % 40) * 3 - 20))"),
    Workload("to_radians", "trig", "math::to_radians(720.0 * u - 360.0)"),
    Workload("to_radians_direct", "trig", "(720.0 * u - 360.0) * 0.017453292519943295"),
    Workload("to_degrees", "trig", "math::to_degrees(12.0 * u - 6.0)"),
    Workload("to_degrees_direct", "trig", "(12.0 * u - 6.0) * 57.29577951308232"),
    Workload("asinh_moderate", "inverse_hyperbolic", "math::asinh(4.0 * u - 2.0)"),
    Workload("asinh_tiny", "inverse_hyperbolic", "math::asinh(1.0e-10 * u)"),
    Workload("asinh_huge", "inverse_hyperbolic", "math::asinh(1.0e300 * (1.0 + u))"),
    Workload("asinh_exceptional", "inverse_hyperbolic", "math::asinh(exc_x(k))", needs_prelude=True),
    Workload("acosh_near_one", "inverse_hyperbolic", "math::acosh(1.0 + 1.0e-6 * u)"),
    Workload("acosh_moderate", "inverse_hyperbolic", "math::acosh(1.0 + 20.0 * u)"),
    Workload("acosh_huge", "inverse_hyperbolic", "math::acosh(1.0e300 * (1.0 + u))"),
    Workload("atanh_tiny", "inverse_hyperbolic", "math::atanh(1.0e-10 * u)"),
    Workload("atanh_moderate", "inverse_hyperbolic", "math::atanh(1.8 * u - 0.9)"),
    Workload("atanh_near_one", "inverse_hyperbolic", "math::atanh(1.0 - 1.0e-9 * (u + 0.1))"),
    Workload("log_base_2", "log", "math::log(1.0 + 1000.0 * u, 2.0)"),
    Workload("log_base_10", "log", "math::log(1.0 + 1000.0 * u, 10.0)"),
    Workload("log_base_half", "log", "math::log(1.0 + 1000.0 * u, 0.5)"),
    Workload("log_base_3", "log", "math::log(1.0 + 1000.0 * u, 3.0)"),
    Workload("log_base_near_one", "log", "math::log(1.0 + 1000.0 * u, 1.0000001)"),
    Workload("log_naive_quotient", "log", "math::ln(1.0 + 1000.0 * u) / math::ln(3.0)"),
    Workload("fmod_smaller", "remainder", "math::fmod(1.0 + u, 3.0 + u)"),
    Workload("fmod_near_equal", "remainder", "math::fmod(1.0 + u, 1.0 + u * 0.5)"),
    Workload("fmod_exact_multiple", "remainder", "math::fmod(((k % 64) + 1) as f64 * 0.75, 0.75)"),
    Workload("fmod_mixed_sign", "remainder", "math::fmod((u - 0.5) * 1000.0, (0.5 - u) * 7.0 + 0.1)"),
    Workload("fmod_subnormal_divisor", "remainder", "math::fmod(1.0e300 * (1.0 + u), 5.0e-324 * ((k % 7) as f64 + 1.0))"),
    Workload("fmod_worst", "remainder", "math::fmod(1.7976931348623157e308, 5.0e-324)"),
    Workload("remainder_smaller", "remainder", "math::remainder(1.0 + u, 3.0 + u)"),
    Workload("remainder_tie", "remainder", "math::remainder(((k % 64) as f64) + 0.5, 1.0)"),
    Workload("remainder_mixed_sign", "remainder", "math::remainder((u - 0.5) * 1000.0, (0.5 - u) * 7.0 + 0.1)"),
    Workload("remainder_worst", "remainder", "math::remainder(1.7976931348623157e308, 5.0e-324)"),
    Workload("remainder_baseline_naive", "remainder", "(1.0 + u) - math::round_ties_even((1.0 + u) / 0.7) * 0.7"),
    Workload("rte_integral", "rounding", "math::round_ties_even(((k % 200) - 100) as f64)"),
    Workload("rte_fractional", "rounding", "math::round_ties_even(100.0 * u - 50.0)"),
    Workload("rte_tie", "rounding", "math::round_ties_even(((k % 200) - 100) as f64 + 0.5)"),
    Workload("rte_subnormal", "rounding", "math::round_ties_even(5.0e-324 * ((k % 1000) as f64 + 1.0))"),
    Workload("next_up_chain", "rounding", "math::next_up(math::next_up(math::next_up(u)))"),
    Workload("next_down_chain", "rounding", "math::next_down(math::next_down(math::next_down(u - 0.5)))"),
    Workload("next_independent", "rounding", "math::next_up(u) + math::next_down(u + 1.0)"),
    Workload("ldexp_shift", "scaling", "math::ldexp(0.5 + u, k % 64 - 32)"),
    Workload("ldexp_subnormal", "scaling", "math::ldexp(1.0 + u, k % 60 - 1080)"),
    Workload("ldexp_extreme", "scaling", "math::ldexp(1.0 + u, i64::MAX - k % 4 - (k % 2) * 4611686018427387904)"),
    Workload("frexp_normal", "scaling", "frexp_mix(1.0e10 * (1.0 + u))", needs_prelude=True),
    Workload("frexp_subnormal", "scaling", "frexp_mix(1.0e-310 * (1.0 + u))", needs_prelude=True),
    Workload("sin", "trig", "math::sin(40.0 * u - 20.0)"),
    Workload("cos", "trig", "math::cos(40.0 * u - 20.0)"),
    Workload("tan", "trig", "math::tan(3.0 * u - 1.5)"),
    Workload("atan2", "trig", "math::atan2(u - 0.5, 0.7 - u)"),
    Workload("ln", "log", "math::ln(0.001 + 1000.0 * u)"),
    Workload("exp", "exp", "math::exp(40.0 * u - 20.0)"),
    Workload("hypot", "hypot", "math::hypot(10.0 * u, 3.0 - u)"),
    Workload("sqrt", "sqrt", "math::sqrt(100.0 * u)", lambda u, k: math.sqrt(100.0 * u)),
    Workload("mul_add", "fma", "math::mul_add(u, 1.5, 0.25)", lambda u, k: _fma(u, 1.5, 0.25)),
    Workload("floor", "round", "math::floor(100.0 * u - 50.0)", lambda u, k: float(math.floor(100.0 * u - 50.0))),
    Workload("ceil", "round", "math::ceil(100.0 * u - 50.0)", lambda u, k: math.copysign(float(math.ceil(100.0 * u - 50.0)), 100.0 * u - 50.0)),
]
WORKLOAD_BY_NAME = {w.name: w for w in WORKLOADS}
SMOKE_WORKLOADS = ["control_loop", "powi_large", "powf_mixed", "sqrt", "floor"]


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def render_source(wl: Workload, mode: str, n: int) -> str:
    """`latency` feeds each result back into the next input state (dependent chain);
    `throughput` advances the state independently of results (independent iterations)."""
    feedback = "        s = s ^ (core::bits(y) as u64)\n" if mode == "latency" else ""
    prelude = PRELUDE if wl.needs_prelude else "use std::math\n"
    return f"""{prelude}
fn kernel(n: i64) -> i64 {{
    let mut s: u64 = 88172645463325252
    let mut acc: i64 = 0
    let mut y: f64 = 0.0
    for i in 0..n {{
{feedback}        s = s ^ (s << 13)
        s = s ^ (s >> 7)
        s = s ^ (s << 17)
        let u: f64 = ((s >> 11) as f64) * (1.0 / 9007199254740992.0)
        let k: i64 = (s >> 40) as i64
        y = {wl.expr}
        acc = acc ^ core::bits(y)
    }}
    acc
}}

pub fn main() -> i64 ! IO {{
    println(kernel({n}))
    0
}}
"""


def model_digest(wl: Workload, mode: str, n: int) -> int | None:
    """Exact Python result of `kernel(n)` for workloads whose reference is exactly computable."""
    import struct

    if wl.ref is None:
        return None
    s, acc, y = 88172645463325252, 0, 0.0
    for _ in range(n):
        if mode == "latency":
            s ^= struct.unpack("<Q", struct.pack("<d", y))[0]
        s ^= (s << 13) & MASK64
        s ^= s >> 7
        s ^= (s << 17) & MASK64
        u = float(s >> 11) * (1.0 / 9007199254740992.0)
        y = wl.ref(u, s >> 40)
        acc ^= struct.unpack("<q", struct.pack("<d", y))[0]
    return acc


# ---------------------------------------------------------------------------
# Sides: binary + runtime + std tree
# ---------------------------------------------------------------------------

def tree_digest(root: Path) -> str:
    h = hashlib.sha256()
    for p in sorted(root.rglob("*.tr")):
        h.update(p.relative_to(root).as_posix().encode() + b"\0")
        h.update(bench_run.sha256_file(p).encode() + b"\0")
    return h.hexdigest()


class Side:
    def __init__(self, label: str, trout: Path, rt: Path | None, std: Path):
        for p, what in ((trout, "trout binary"), (std, "std directory")):
            if not p.exists():
                raise SystemExit(f"error: {label} {what} not found: {p}")
        if rt is not None and not rt.is_file():
            raise SystemExit(f"error: {label} runtime archive not found: {rt}")
        self.label, self.trout, self.rt, self.std = label, trout.resolve(), rt and rt.resolve(), std.resolve()

    def env(self, std: Path | None = None) -> dict[str, str]:
        env = os.environ.copy()
        env["TROUT_STD_PATH"] = str(std or self.std)
        if self.rt is not None:
            env["TROUT_RT_ARCHIVE"] = str(self.rt)
        return env

    def identity(self) -> dict[str, Any]:
        return {
            "label": self.label,
            "trout_bin": str(self.trout),
            "trout_sha256": bench_run.sha256_file(self.trout),
            "trout_version": db.measure_command([str(self.trout), "--version"])["stdout"].strip(),
            "rt_archive": str(self.rt) if self.rt else None,
            "rt_sha256": bench_run.sha256_file(self.rt) if self.rt else None,
            "std_dir": str(self.std),
            "std_digest": tree_digest(self.std),
            "git": conc.git_info(self.std.parent),
        }


def build(side: Side, src: Path, out: Path, flags: list[str], cache: Path, std: Path | None = None) -> dict[str, Any]:
    cmd = [str(side.trout), "build", "--bin", *flags, *bench_run.native_flags(side.rt),
           "--cache-dir", str(cache), "-o", str(out), str(src)]
    res = db.measure_command(cmd, cwd=src.parent, env=side.env(std))
    if res["returncode"] != 0 or not out.is_file():
        raise RuntimeError(f"{side.label}: build failed ({res['returncode']}): {res['stderr'][-600:]}")
    return res


def verify_std_binding(side: Side) -> dict[str, Any]:
    """Prove the compiler loads `side.std`: overlay a probe function and require the program to
    return its nonce. A compiler that ignored TROUT_STD_PATH would fail to compile the probe."""
    nonce = int(hashlib.sha256(side.identity()["std_digest"].encode()).hexdigest()[:8], 16)
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        overlay = tmp_path / "std"
        shutil.copytree(side.std, overlay)
        with (overlay / "math.tr").open("a", encoding="utf-8") as f:
            f.write(f"\npub fn __bench_probe() -> i64 {{\n    {nonce}\n}}\n")
        src = tmp_path / "probe.tr"
        src.write_text("use std::math\n\npub fn main() -> i64 ! IO {\n    println(math::__bench_probe())\n    0\n}\n")
        exe = tmp_path / bench_run.executable("probe")
        build(side, src, exe, BACKENDS["cranelift"], tmp_path / "cache", std=overlay)
        out = db.measure_command([str(exe)], cwd=tmp_path)["stdout"].strip()
    if out != str(nonce):
        raise RuntimeError(f"{side.label}: compiler does not load TROUT_STD_PATH (probe printed {out!r})")
    return {"verified": True, "probe_nonce": nonce}


# ---------------------------------------------------------------------------
# Cases
# ---------------------------------------------------------------------------

def case_specs(suite: str, only: list[str] | None, backends: list[str], modes: list[str],
               iters: int, controls: bool) -> list[dict[str, Any]]:
    names = only or (SMOKE_WORKLOADS if suite == "smoke" else [w.name for w in WORKLOADS])
    specs: list[dict[str, Any]] = []
    for name in names:
        wl = WORKLOAD_BY_NAME[name]
        for mode in modes:
            src = render_source(wl, mode, iters)
            for be in backends:
                specs.append({"id": f"{name}/{mode}/{be}", "kind": "workload", "workload": name, "family": wl.family,
                              "mode": mode, "backend": be, "iters": iters, "source": src, "source_sha256": sha256_text(src)})
    if controls:
        for c in CONTROLS if suite != "smoke" else CONTROLS[:1]:
            path = REPO / "benchmarks/trout" / f"{c}.tr"
            specs.append({"id": f"control/{c}/llvm", "kind": "control", "workload": c, "family": "control",
                          "mode": "control", "backend": "llvm", "iters": 0, "source_path": str(path),
                          "source_sha256": bench_run.sha256_file(path)})
    return specs


class BuiltCase:
    def __init__(self, spec: dict[str, Any], exe: Path, record: dict[str, Any]):
        self.spec, self.exe, self.record = spec, exe, record


def build_case(side: Side, spec: dict[str, Any], tmp: Path) -> BuiltCase:
    d = tmp / spec["id"].replace("/", "_")
    d.mkdir(parents=True)
    if spec["kind"] == "workload":
        src = d / "bench.tr"
        src.write_text(spec["source"])
    else:
        src = Path(spec["source_path"])
    exe = d / bench_run.executable("bench")
    flags = BACKENDS[spec["backend"]]
    cold = build(side, src, exe, flags, d / "cache")
    warm = build(side, src, exe, flags, d / "cache")
    first = db.measure_command([str(exe)], cwd=d)
    if first["returncode"] != 0:
        raise RuntimeError(f"{side.label}: {spec['id']} exited {first['returncode']}: {first['stderr'][-300:]}")
    digest = first["stdout"].strip()
    verified, detail = True, "ok"
    if spec["kind"] == "workload":
        wl = WORKLOAD_BY_NAME[spec["workload"]]
        want = model_digest(wl, spec["mode"], spec["iters"]) if spec["iters"] <= 200_000 else None
        if want is not None and digest != str(want):
            verified, detail = False, f"output {digest} != exact model {want}"
    record = {
        "spec": {k: v for k, v in spec.items() if k not in ("source",)},
        "build": {"cold_ms": round(cold["wall_ms"], 3), "warm_ms": round(warm["wall_ms"], 3),
                  "peak_rss_kib": cold["maxrss_kib"]},
        "size": {"raw_bytes": exe.stat().st_size, "stripped_bytes": bench_run.stripped_size(exe, d)},
        "correctness": {"verified": verified, "digest": digest, "detail": detail,
                        "reference": "exact-model" if spec["kind"] == "workload" and verified and
                        WORKLOAD_BY_NAME[spec["workload"]].ref is not None and spec["iters"] <= 200_000 else "none"},
        "first_run_ms": round(first["wall_ms"], 4),
    }
    return BuiltCase(spec, exe, record)


def run_once(bc: BuiltCase) -> tuple[float, float]:
    r = db.measure_command([str(bc.exe)], cwd=bc.exe.parent)
    if r["returncode"] != 0 or r["stdout"].strip() != bc.record["correctness"]["digest"]:
        bc.record["correctness"]["verified"] = False
        bc.record["correctness"]["detail"] = f"unstable output on timed run: {r['stdout'].strip()!r}"
    return r["wall_ms"], float(r["maxrss_kib"])


def measure_pair(sides: list[Side], specs: list[dict[str, Any]], pairs: int, warmup: int) -> list[dict[str, Any]]:
    """Alternate AB/BA order per trial; return one report per side."""
    reports = [{"cases": {}} for _ in sides]
    with tempfile.TemporaryDirectory() as t:
        tmp = Path(t)
        for spec in specs:
            built = [build_case(s, spec, tmp / s.label) for s in sides]
            wall = [[] for _ in sides]
            rss = [[] for _ in sides]
            for _ in range(warmup):
                for bc in built:
                    run_once(bc)
            for trial in range(pairs):
                order = range(len(sides)) if trial % 2 == 0 else reversed(range(len(sides)))
                for i in order:
                    w, r = run_once(built[i])
                    wall[i].append(w)
                    rss[i].append(r)
            for i, bc in enumerate(built):
                n = max(spec["iters"], 1)
                bc.record["metrics"] = {
                    "wall_ms": conc.summarize_samples(wall[i]),
                    "maxrss_kib": conc.summarize_samples(rss[i]),
                }
                if spec["kind"] == "workload":
                    bc.record["metrics"]["ns_per_op_median"] = round(bc.record["metrics"]["wall_ms"]["median"] * 1e6 / n, 3)
                reports[i]["cases"][spec["id"]] = bc.record
            print(f"  {spec['id']}: median {[r['cases'][spec['id']]['metrics']['wall_ms']['median'] for r in reports]} ms", flush=True)
    return reports


def tool_cases(sides: list[Side], pairs: int, warmup: int) -> list[dict[str, Any]]:
    """Check/verify latency on the side's own std/math.tr (not part of the generated-code gate)."""
    out = [{} for _ in sides]
    for name, args in (("check", ["check"]), ("verify", ["verify", "--strict"])):
        samples = [[] for _ in sides]
        ok = [True] * len(sides)
        for trial in range(warmup + pairs):
            order = range(len(sides)) if trial % 2 == 0 else reversed(range(len(sides)))
            for i in order:
                s = sides[i]
                r = db.measure_command([str(s.trout), *args, str(s.std / "math.tr")], cwd=s.std.parent, env=s.env())
                ok[i] = ok[i] and r["returncode"] == 0
                if trial >= warmup:
                    samples[i].append(r["wall_ms"])
        for i in range(len(sides)):
            out[i][f"tool/{name}_std_math"] = {
                "spec": {"id": f"tool/{name}_std_math", "kind": "tool", "source_sha256": tree_digest(sides[i].std)},
                "correctness": {"verified": ok[i], "digest": "exit0", "detail": "ok" if ok[i] else "nonzero exit"},
                "metrics": {"wall_ms": conc.summarize_samples(samples[i])},
            }
    return out


def host_block() -> dict[str, Any]:
    return conc.host_info() | {"python": sys.version.split()[0]}


def assemble(sides: list[Side], suite: str, cfg: dict[str, Any], reports: list[dict[str, Any]]) -> list[dict[str, Any]]:
    docs = []
    for side, rep in zip(sides, reports):
        ident = side.identity()
        docs.append({
            "schema": SCHEMA, "schema_version": SCHEMA_VERSION, "suite": suite,
            "config": {k: v for k, v in cfg.items() if k != "specs"},
            "host": host_block(), "side": ident,
            "std_binding": verify_std_binding(side),
            "commands": cfg.get("commands", []),
            "cases": rep["cases"],
        })
    return docs


# ---------------------------------------------------------------------------
# Comparison
# ---------------------------------------------------------------------------

PASS, REGRESSION, INVALID, INCONCLUSIVE = "pass", "regression", "invalid", "inconclusive"
EXIT = {PASS: 0, REGRESSION: 1, INVALID: 2, INCONCLUSIVE: 3}


def _provenance_errors(base: dict, cand: dict, aa: bool, expect_std_change: bool) -> list[str]:
    errs = []
    for doc, name in ((base, "base"), (cand, "cand")):
        if doc.get("schema") != SCHEMA or doc.get("schema_version") != SCHEMA_VERSION:
            errs.append(f"{name}: unsupported schema")
        s = doc.get("side", {})
        for key in ("trout_sha256", "std_digest"):
            if not s.get(key):
                errs.append(f"{name}: missing {key}")
        if not doc.get("std_binding", {}).get("verified"):
            errs.append(f"{name}: std tree binding not verified")
    if errs:
        return errs
    for key in ("os", "arch", "cpu_model"):
        if base["host"].get(key) != cand["host"].get(key):
            errs.append(f"host mismatch: {key} {base['host'].get(key)!r} != {cand['host'].get(key)!r}")
    for key in ("suite",):
        if base.get(key) != cand.get(key):
            errs.append(f"{key} mismatch")
    bc, cc = base["config"], cand["config"]
    for key in ("iters", "backends", "modes"):
        if bc.get(key) != cc.get(key):
            errs.append(f"config mismatch: {key}")
    bs, cs = base["side"], cand["side"]
    if aa:
        for key in ("trout_sha256", "rt_sha256", "std_digest"):
            if bs.get(key) != cs.get(key):
                errs.append(f"A/A requires identical sides but {key} differs")
    elif expect_std_change and bs["std_digest"] == cs["std_digest"]:
        errs.append("both sides load the same std tree but different math sources were expected")
    return errs


def compare_reports(base: dict, cand: dict, *, aa: bool = False, expect_std_change: bool = False,
                    allow_output_change: set[str] | None = None, min_samples: int | None = None,
                    median_limit: float = 2.0, p95_limit: float = 5.0) -> dict[str, Any]:
    allow = allow_output_change or set()
    errs = _provenance_errors(base, cand, aa, expect_std_change)
    cases: dict[str, Any] = {}
    if errs:
        return {"verdict": INVALID, "errors": errs, "cases": cases}
    need = min_samples if min_samples is not None else SUITES.get(base.get("suite", ""), {}).get("min_samples", 30)
    for cid in sorted(set(base["cases"]) | set(cand["cases"])):
        b, c = base["cases"].get(cid), cand["cases"].get(cid)
        if b is None or c is None:
            cases[cid] = {"verdict": INVALID, "detail": f"missing in {'base' if b is None else 'cand'}"}
            continue
        if b["spec"].get("source_sha256") != c["spec"].get("source_sha256") and not cid.startswith("tool/"):
            cases[cid] = {"verdict": INVALID, "detail": "input/source digest mismatch"}
            continue
        if not (b["correctness"]["verified"] and c["correctness"]["verified"]):
            cases[cid] = {"verdict": INVALID, "detail": f"unverified output: {b['correctness']['detail']} / {c['correctness']['detail']}"}
            continue
        family = b["spec"].get("family", "")
        changed = b["correctness"]["digest"] != c["correctness"]["digest"]
        documented = changed and family in allow
        if changed and not documented:
            cases[cid] = {"verdict": INVALID, "detail": "undocumented output change"}
            continue
        bw, cw = b["metrics"]["wall_ms"]["samples"], c["metrics"]["wall_ms"]["samples"]
        if len(bw) != len(cw) or len(bw) < need:
            cases[cid] = {"verdict": INVALID, "detail": f"need >= {need} paired samples, have {len(bw)}/{len(cw)}"}
            continue
        med = conc.paired_delta_ci95(bw, cw, stat="median")
        p95 = conc.paired_delta_ci95(bw, cw, stat="p95")
        verdict, detail = conc.classify_gate(med, p95, median_limit, p95_limit)
        entry = {"verdict": verdict, "detail": detail, "median": med, "p95": p95, "documented_output_change": documented}
        if "maxrss_kib" in b["metrics"]:
            rss = conc.paired_delta_ci95(b["metrics"]["maxrss_kib"]["samples"], c["metrics"]["maxrss_kib"]["samples"])
            entry["rss_median"] = rss
            if rss["ci95_low_pct"] > 0.0 and rss["delta_pct"] > median_limit and verdict == PASS:
                entry["verdict"], entry["detail"] = REGRESSION, f"peak RSS +{rss['delta_pct']:.2f}%"
        if "size" in b and cid.startswith("control/") and c["size"]["stripped_bytes"] > b["size"]["stripped_bytes"] * 1.005:
            entry["verdict"], entry["detail"] = REGRESSION, "unused-build size growth > 0.5%"
        if aa and entry["verdict"] == REGRESSION:
            # Identical artifacts cannot regress: this is measurement noise, not a finding.
            entry["verdict"], entry["detail"] = INCONCLUSIVE, f"A/A noise exceeded gate: {entry['detail']}"
        cases[cid] = entry
    verdicts = {v["verdict"] for v in cases.values()}
    overall = next((v for v in (INVALID, REGRESSION, INCONCLUSIVE) if v in verdicts), PASS)
    return {"verdict": overall, "errors": [], "cases": cases,
            "base": base["side"]["git"].get("commit"), "cand": cand["side"]["git"].get("commit")}


def print_summary(comp: dict[str, Any]) -> None:
    for e in comp["errors"]:
        print(f"INVALID: {e}")
    for cid, v in comp["cases"].items():
        d = f" {v['median']['delta_pct']:+.2f}% [{v['median']['ci95_low_pct']:+.2f}, {v['median']['ci95_high_pct']:+.2f}]" if "median" in v else ""
        print(f"{v['verdict']:12} {cid}{d}  {v['detail']}")
    print(f"overall: {comp['verdict']}")


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def _side(label: str, trout: str | None, rt: str | None, std: str | None) -> Side:
    trout_p = Path(trout) if trout else bench_run.discover_trout()
    if trout_p is None:
        raise SystemExit("error: trout binary not found; pass --trout-bin or set TROUT_BIN")
    rt_p = Path(rt) if rt else bench_run.discover_trout_rt_archive()
    if not std:
        raise SystemExit(f"error: {label} requires an explicit std directory (missing provenance)")
    return Side(label, trout_p, rt_p, Path(std))


def _config(args: argparse.Namespace, suite: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    preset = SUITES[suite]
    iters = args.iters or preset["iters"]
    backends = args.backends.split(",") if args.backends else (["cranelift", "llvm"] if suite == "smoke" else list(BACKENDS))
    modes = ["latency", "throughput"]
    only = args.only.split(",") if args.only else None
    specs = case_specs(suite, only, backends, modes, iters, not args.no_controls)
    cfg = {"iters": iters, "backends": backends, "modes": modes, "pairs": args.pairs or preset["pairs"],
           "warmup": preset["warmup"] if args.warmup is None else args.warmup,
           "wasm": "not measured: pinned Wasm engines are outside this harness",
           "allocation_counts": "not measured; kernels are scalar and use no pools",
           "commands": [" ".join(sys.argv)]}
    return cfg, specs


def cmd_run(args: argparse.Namespace) -> int:
    suite = "smoke" if args.mode == "smoke" else args.suite
    cfg, specs = _config(args, suite)
    if args.mode == "ab":
        base = _side("base", args.base_trout or args.trout_bin, args.base_rt or args.rt, args.base_std or args.std)
        cand = _side("cand", args.cand_trout or args.trout_bin, args.cand_rt or args.rt, args.cand_std or args.std)
        sides = [base, cand]
    else:
        sides = [_side("cand", args.trout_bin, args.rt, args.std)]
    reports = measure_pair(sides, specs, cfg["pairs"], cfg["warmup"])
    if args.mode != "smoke" and not args.no_tools:
        for rep, extra in zip(reports, tool_cases(sides, cfg["pairs"], cfg["warmup"])):
            rep["cases"].update(extra)
    docs = assemble(sides, suite, cfg, reports)
    out = Path(args.out_dir or REPO / "target/benchmarks/math-f64")
    out.mkdir(parents=True, exist_ok=True)
    for s, d in zip(sides, docs):
        (out / f"{s.label}.json").write_text(json.dumps(d, indent=2))
    bad = [c for d in docs for c, r in d["cases"].items() if not r["correctness"]["verified"]]
    if bad:
        print(f"INVALID: unverified outputs: {bad}")
        return EXIT[INVALID]
    if args.mode != "ab":
        print(f"wrote {out}")
        return 0
    comp = compare_reports(docs[0], docs[1], aa=args.aa, expect_std_change=args.expect_std_change,
                           allow_output_change=set(filter(None, args.allow_output_change.split(","))),
                           min_samples=None if suite != "smoke" else 2)
    (out / "comparison.json").write_text(json.dumps(comp, indent=2))
    print_summary(comp)
    # Hosted smoke never asserts on timing.
    return 0 if suite == "smoke" and comp["verdict"] in (REGRESSION, INCONCLUSIVE) else EXIT[comp["verdict"]]


def cmd_compare(args: argparse.Namespace) -> int:
    base, cand = (json.loads(Path(p).read_text()) for p in (args.base, args.cand))
    comp = compare_reports(base, cand, aa=args.aa, expect_std_change=args.expect_std_change,
                           allow_output_change=set(filter(None, args.allow_output_change.split(","))))
    print_summary(comp)
    return EXIT[comp["verdict"]]


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="mode", required=True)
    for name in ("smoke", "capture", "ab"):
        s = sub.add_parser(name)
        s.add_argument("--suite", choices=["controlled"], default="controlled")
        s.add_argument("--trout-bin"), s.add_argument("--rt"), s.add_argument("--std")
        s.add_argument("--out-dir")
        s.add_argument("--only"), s.add_argument("--backends")
        s.add_argument("--iters", type=int), s.add_argument("--pairs", type=int), s.add_argument("--warmup", type=int)
        s.add_argument("--no-controls", action="store_true"), s.add_argument("--no-tools", action="store_true")
        if name == "ab":
            for side in ("base", "cand"):
                s.add_argument(f"--{side}-trout"), s.add_argument(f"--{side}-rt"), s.add_argument(f"--{side}-std")
            s.add_argument("--aa", action="store_true", help="same artifacts on both sides (noise measurement)")
            s.add_argument("--expect-std-change", action="store_true")
            s.add_argument("--allow-output-change", default="", help="comma list of families with documented bit changes")
        s.set_defaults(func=cmd_run)
    c = sub.add_parser("compare")
    c.add_argument("base"), c.add_argument("cand")
    c.add_argument("--aa", action="store_true"), c.add_argument("--expect-std-change", action="store_true")
    c.add_argument("--allow-output-change", default="")
    c.set_defaults(func=cmd_compare)
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
