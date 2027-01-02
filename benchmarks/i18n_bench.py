#!/usr/bin/env python3
"""Controlled benchmark, paired A/B regression gate, and footprint suite for
Trout portable & native internationalization (Epics #292 and #294; #295-#306).

Reuses the measurement, RSS launcher (`measure_rss.c`), paired 95% bootstrap CI,
and regression gate primitives from `benchmarks/run.py`, `benchmarks/describe_bench.py`,
and `benchmarks/concurrency.py`.

Modes:
  smoke    Fast CI smoke check (2 trials, 0 warmups, tiny loops; no timing gates)
  capture  Single-toolchain controlled capture (>=2 warmups, >=30 trials) covering
           protected controls, all #295-#306 workloads, footprint ladder, generator
           timings, and Node ICU 78.3 reference numbers
  ab       Alternating paired AB/BA comparison between a pre-series baseline toolchain
           (e.g., origin/main) and the candidate toolchain on all protected controls
           (noop, sieve, json_parse, unicode_case_fold, str_cmp_hash, time_rfc3339,
           fmt_ascii) across Cranelift and LLVM release, plus candidate #295-#306
           first-accepted baselines and cumulative footprint ladder
  compare  Re-evaluate two saved reports with provenance and gate checks

Exit codes: 0 pass, 1 regression, 2 invalid provenance/output, 3 inconclusive.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import math
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

import concurrency as conc  # noqa: E402
import describe_bench as db  # noqa: E402
import run as bench_run  # noqa: E402

SCHEMA = "trout-i18n-bench"
SCHEMA_VERSION = 1

SUITES: dict[str, dict[str, int]] = {
    "smoke": {"trials": 2, "warmup": 0, "scale": 1},
    "controlled": {"trials": 30, "warmup": 2, "scale": 2},
}

BACKENDS: dict[str, list[str]] = {
    "cranelift": ["--bin", "--backend", "cranelift"],
    "llvm": ["--bin", "--release"],
}


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def cmd_stdout(cmd: list[str], cwd: Path = REPO) -> str:
    res = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if res.returncode != 0:
        return "unknown"
    return res.stdout.strip()


def cpu_model_name() -> str:
    if Path("/proc/cpuinfo").is_file():
        for line in Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="ignore").splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    return platform.processor() or platform.machine()


def collect_provenance(trout_bin: Path, rt_archive: Path, repo_dir: Path) -> dict[str, Any]:
    cldr_manifest = REPO / "data/i18n/cldr-48-manifest.json"
    tz_manifest = REPO / "data/i18n/tzdb-2026e-manifest.json"
    cldr_ver = "none"
    tz_ver = "none"
    if cldr_manifest.is_file():
        cldr_ver = json.loads(cldr_manifest.read_text(encoding="utf-8")).get("cldr_version", "unknown")
    if tz_manifest.is_file():
        tz_ver = json.loads(tz_manifest.read_text(encoding="utf-8")).get("tzdb_version", "unknown")
    node_ver = cmd_stdout(["node", "--version"]) if shutil.which("node") else "unavailable"
    icu_ver = (
        cmd_stdout(["node", "-p", "process.versions.icu"]) if shutil.which("node") else "unavailable"
    )
    launcher = bench_run.ensure_launcher()
    return {
        "git_rev": cmd_stdout(["git", "rev-parse", "HEAD"], cwd=repo_dir),
        "git_short": cmd_stdout(["git", "rev-parse", "--short", "HEAD"], cwd=repo_dir),
        "trout_bin": str(trout_bin.resolve()),
        "trout_bin_sha256": sha256_file(trout_bin),
        "trout_rt_archive": str(rt_archive.resolve()),
        "trout_rt_sha256": sha256_file(rt_archive),
        "rustc_version": cmd_stdout(["rustc", "--version"]),
        "node_version": node_ver,
        "icu_version": icu_ver,
        "cldr_version": cldr_ver,
        "tzdb_version": tz_ver,
        "unicode_version": "17.0.0",
        "os": sys.platform,
        "arch": platform.machine(),
        "kernel": platform.release(),
        "cpu_model": cpu_model_name(),
        "cpu_count": os.cpu_count() or 1,
        "rss_source": "launcher" if launcher is not None else "python-wait4",
    }


def summarize_samples(samples_ms: list[float], rss_kib: list[int], ops_per_run: int) -> dict[str, Any]:
    ordered = sorted(samples_ms)
    n = len(ordered)
    med = statistics.median(ordered)
    p95_idx = min(n - 1, max(0, int(math.ceil(0.95 * n)) - 1))
    p95 = ordered[p95_idx]
    throughput = (ops_per_run / (med / 1000.0)) if (ops_per_run > 0 and med > 0.0) else 0.0
    return {
        "trials": n,
        "ops_per_run": ops_per_run,
        "median_ms": round(med, 4),
        "p95_ms": round(p95, 4),
        "min_ms": round(ordered[0], 4),
        "max_ms": round(ordered[-1], 4),
        "ops_per_sec": round(throughput, 2),
        "peak_rss_kib": max(rss_kib) if rss_kib else 0,
        "samples_ms": [round(x, 4) for x in samples_ms],
    }


def build_trout_binary(
    trout_bin: Path,
    rt_archive: Path,
    src_path: Path,
    out_bin: Path,
    backend_flags: list[str],
    cache_dir: Path,
) -> dict[str, Any]:
    env = os.environ.copy()
    env["TROUT_BIN"] = str(trout_bin)
    env["TROUT_RT_ARCHIVE"] = str(rt_archive)
    env["TROUT_CACHE_DIR"] = str(cache_dir)
    cmd = [str(trout_bin), "build", *backend_flags, "-o", str(out_bin), str(src_path)]
    m = db.measure_command(cmd, cwd=src_path.parent, env=env)
    if m["returncode"] != 0:
        raise RuntimeError(
            f"build failed for {src_path.name} ({backend_flags}):\nstdout={m['stdout']}\nstderr={m['stderr']}"
        )
    raw_bytes = out_bin.stat().st_size
    stripped_path = out_bin.with_suffix(".stripped")
    shutil.copy2(out_bin, stripped_path)
    stripped_bytes = raw_bytes
    if shutil.which("strip"):
        s_res = subprocess.run(["strip", str(stripped_path)], capture_output=True)
        if s_res.returncode == 0:
            stripped_bytes = stripped_path.stat().st_size
    stripped_path.unlink(missing_ok=True)
    return {
        "build_ms": round(m["wall_ms"], 4),
        "build_rss_kib": m["maxrss_kib"],
        "raw_bytes": raw_bytes,
        "stripped_bytes": stripped_bytes,
    }


def run_binary_trials(
    exe: Path,
    *,
    warmup: int,
    trials: int,
    ops_per_run: int,
    env: dict[str, str] | None = None,
) -> dict[str, Any]:
    run_env = os.environ.copy()
    run_env["LC_ALL"] = "de_DE.UTF-8"
    run_env["LANG"] = "tr_TR.UTF-8"
    run_env["TZ"] = "Pacific/Auckland"
    if env:
        run_env.update(env)

    expected_out: str | None = None
    for _ in range(warmup):
        m = db.measure_command([str(exe)], cwd=exe.parent, env=run_env)
        if m["returncode"] != 0:
            raise RuntimeError(f"warmup failed ({exe.name}): rc={m['returncode']} stderr={m['stderr']}")
        if expected_out is None:
            expected_out = m["stdout"].strip()

    samples: list[float] = []
    rss: list[int] = []
    for _ in range(trials):
        m = db.measure_command([str(exe)], cwd=exe.parent, env=run_env)
        if m["returncode"] != 0:
            raise RuntimeError(f"trial failed ({exe.name}): rc={m['returncode']} stderr={m['stderr']}")
        out_s = m["stdout"].strip()
        if expected_out is None:
            expected_out = out_s
        elif out_s != expected_out:
            raise RuntimeError(f"non-deterministic stdout on {exe.name}: {out_s!r} != {expected_out!r}")
        samples.append(m["wall_ms"])
        rss.append(m["maxrss_kib"])

    summary = summarize_samples(samples, rss, ops_per_run)
    summary["stdout"] = expected_out or ""
    return summary


def run_paired_binary_trials(
    base_exe: Path,
    cand_exe: Path,
    *,
    warmup: int,
    trials: int,
    ops_per_run: int,
) -> tuple[dict[str, Any], dict[str, Any]]:
    run_env = os.environ.copy()
    run_env["LC_ALL"] = "de_DE.UTF-8"
    run_env["LANG"] = "tr_TR.UTF-8"
    run_env["TZ"] = "Pacific/Auckland"

    def run_one(exe: Path) -> dict[str, Any]:
        m = db.measure_command([str(exe)], cwd=exe.parent, env=run_env)
        if m["returncode"] != 0:
            raise RuntimeError(f"paired run failed ({exe}): rc={m['returncode']} stderr={m['stderr']}")
        return m

    # Warmups alternating AB / BA
    for w in range(warmup):
        if w % 2 == 0:
            run_one(base_exe)
            run_one(cand_exe)
        else:
            run_one(cand_exe)
            run_one(base_exe)

    base_ms: list[float] = []
    cand_ms: list[float] = []
    base_rss: list[int] = []
    cand_rss: list[int] = []
    base_out: str | None = None
    cand_out: str | None = None

    for t in range(trials):
        if t % 2 == 0:
            mb = run_one(base_exe)
            mc = run_one(cand_exe)
        else:
            mc = run_one(cand_exe)
            mb = run_one(base_exe)
        ob = mb["stdout"].strip()
        oc = mc["stdout"].strip()
        if base_out is None:
            base_out = ob
        elif ob != base_out:
            raise RuntimeError(f"base stdout drift on {base_exe.name}: {ob!r} != {base_out!r}")
        if cand_out is None:
            cand_out = oc
        elif oc != cand_out:
            raise RuntimeError(f"cand stdout drift on {cand_exe.name}: {oc!r} != {cand_out!r}")
        if ob != oc:
            raise RuntimeError(f"output mismatch base vs cand on {base_exe.name}: {ob!r} != {oc!r}")
        base_ms.append(mb["wall_ms"])
        cand_ms.append(mc["wall_ms"])
        base_rss.append(mb["maxrss_kib"])
        cand_rss.append(mc["maxrss_kib"])

    bs = summarize_samples(base_ms, base_rss, ops_per_run)
    bs["stdout"] = base_out or ""
    cs = summarize_samples(cand_ms, cand_rss, ops_per_run)
    cs["stdout"] = cand_out or ""
    return bs, cs


# ---------------------------------------------------------------------------
# Workload Sources (Protected Controls + #295-#306 i18n Series)
# ---------------------------------------------------------------------------

def protected_control_sources(scale: int) -> dict[str, tuple[str, int]]:
    """Existing pre-series workloads that must not regress across #292 + #294."""
    iters_u = 2_500 * scale
    iters_s = 120_000 * scale
    iters_t = 100_000 * scale
    iters_f = 120_000 * scale
    return {
        "noop": ((REPO / "benchmarks/trout/noop.tr").read_text(encoding="utf-8"), 1),
        "sieve": ((REPO / "benchmarks/trout/sieve.tr").read_text(encoding="utf-8"), 5),
        "json_parse": ((REPO / "benchmarks/trout/json_parse.tr").read_text(encoding="utf-8"), 40_000),
        "unicode_case_fold_control": (
            f"""use std::unicode

fn main() -> i64 ! IO {{
    let mut acc: i64 = 0
    for i in 0..{iters_u} {{
        pool p = StackPool::fixed(512)
        let up = match unicode::to_uppercase(mut p, "Straße İstanbul ﬁle") {{
            Ok(s) => s,
            Err(_) => return 1,
        }}
        let lo = match unicode::to_lowercase(mut p, up) {{
            Ok(s) => s,
            Err(_) => return 2,
        }}
        if unicode::eq_fold("straße", "STRASSE") {{
            acc += up.len + lo.len
        }}
    }}
    println(acc)
    0
}}
""",
            iters_u,
        ),
        "str_cmp_hash_control": (
            f"""use std::collections
use std::slice

fn main() -> i64 ! IO {{
    pool mp = StackPool::fixed(16384)
    let mut map = match collections::hash_map[Str, i64](mut mp, 64) {{
        Ok(m) => m,
        Err(_) => return 1,
    }}
    let _ = map.insert("alpha", 11)
    let _ = map.insert("café", 22)
    let _ = map.insert("cafe\\u{{0301}}", 33)
    let _ = map.insert("istanbul", 44)
    let _ = map.insert("straße", 55)
    let mut acc: i64 = 0
    for i in 0..{iters_s} {{
        let k = if i % 5 == 0 {{
            "alpha"
        }} else if i % 5 == 1 {{
            "café"
        }} else if i % 5 == 2 {{
            "cafe\\u{{0301}}"
        }} else if i % 5 == 3 {{
            "istanbul"
        }} else {{
            "straße"
        }}
        acc += match map.get(k) {{ Some(v) => v, None => 0 }}
        acc += match "B".cmp("a") {{ slice::Less => 1, _ => 0 }}
    }}
    println(acc)
    0
}}
""",
            iters_s,
        ),
        "time_rfc3339_control": (
            f"""use std::time

fn main() -> i64 ! IO {{
    let mut acc: i64 = 0
    for i in 0..{iters_t} {{
        pool p = StackPool::fixed(256)
        let st = time::SystemTime {{ secs: 1772955005 + (i % 1000), nanos: 0 }}
        let dt = match time::from_unix_utc(st) {{
            Some(v) => v,
            None => return 1,
        }}
        let s = match time::format_rfc3339(mut p, dt) {{
            Ok(v) => v,
            Err(_) => return 2,
        }}
        acc += s.len
    }}
    println(acc)
    0
}}
""",
            iters_t,
        ),
        "fmt_ascii_control": (
            f"""use std::fmt

fn main() -> i64 ! IO {{
    let mut acc: i64 = 0
    for i in 0..{iters_f} {{
        pool p = StackPool::fixed(256)
        let s = match fmt::format_i64(mut p, 9007199254740993 + i) {{
            Ok(v) => v,
            Err(_) => return 1,
        }}
        acc += s.len
    }}
    println(acc)
    0
}}
""",
            iters_f,
        ),
    }


def i18n_series_sources(scale: int, scratch_dir: Path, trout_bin: Path) -> dict[str, tuple[str, int, str]]:
    """First-accepted benchmark workloads across #295-#306: name -> (source, ops_per_run, issue)."""
    # Compile #298 order_page catalog into scratch_dir so catalog benchmarks can `use order_page`.
    manifest = REPO / "crates/trout-cli/tests/fixtures/i18n/page/catalogs.json"
    order_page_tr = scratch_dir / "order_page.tr"
    comp = subprocess.run(
        [str(trout_bin), "i18n", "compile", "-o", str(order_page_tr), str(manifest)],
        capture_output=True,
        text=True,
    )
    if comp.returncode != 0:
        raise RuntimeError(f"failed to compile order_page.tr: {comp.stderr}")

    # 100-item deterministic multilingual list for #305 direct vs SortKey benchmark.
    words_100 = [
        "café", "cafe\u0301", "CAFE", "cote", "coté", "côte", "côté",
        "istanbul", "ısparta", "İSTANBUL", "ISPARTA", "çay", "dag", "ğ", "şeker", "üzüm",
        "a", "ą", "ć", "ę", "ł", "ń", "ó", "ś", "ź", "ż",
        "ss", "SS", "ß", "straße", "file1", "file2", "file02", "file10", "file20", "file100",
        "a-b", "ab", "b", "B", "á", "Á", "c", "ch", "d", "e", "f", "g", "h", "i",
        "أ", "ب", "ت", "ث", "ج", "ح", "خ", "د", "ذ", "ر", "ز", "س", "ش", "ص", "ض", "ط",
        "ظ", "ع", "غ", "ف", "ق", "ك", "ل", "م", "ن", "ه", "و", "ي",
        "あ", "い", "う", "え", "お", "か", "が", "き", "さ", "た", "な", "は", "ま", "や", "ら", "わ",
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta",
    ]
    assert len(words_100) == 100

    def tr_str(s: str) -> str:
        out = ['"']
        for ch in s:
            cp = ord(ch)
            if ch == "\\":
                out.append("\\\\")
            elif ch == '"':
                out.append('\\"')
            elif 0x20 <= cp <= 0x7E:
                out.append(ch)
            else:
                out.append(f"\\u{{{cp:04x}}}")
        out.append('"')
        return "".join(out)

    word_fn_lines = ["fn word_at(i: i64) -> Str {"]
    for idx, w in enumerate(words_100):
        kw = "if" if idx == 0 else "else if"
        if idx == len(words_100) - 1:
            word_fn_lines.append(f"    else {{ {tr_str(w)} }}")
        else:
            word_fn_lines.append(f"    {kw} i == {idx} {{ {tr_str(w)} }}")
    word_fn_lines.append("}")
    word_fn = "\n".join(word_fn_lines)

    n_bcp = 2_000 * scale
    n_norm_ascii = 50_000 * scale
    n_norm_mix = 1_500 * scale
    n_http = 2_000 * scale
    n_cat = 2_000 * scale
    n_web = 2_000 * scale
    n_load = 150 * scale
    n_num = 1_000 * scale
    n_tz_inst = 2_000 * scale
    n_tz_loc = 1_000 * scale
    n_date = 500 * scale
    n_case = 1_000 * scale
    n_coll_rounds = 4 * scale

    return {
        "p01_bcp47_parse_lookup": (
            f"""use std::i18n::lookup
use std::i18n::tag

fn main() -> i64 ! IO {{
    pool sp = StackPool::fixed(2048)
    let mut sup = match sp.try_alloc_slice[Str](6, "en-US") {{
        Ok(s) => s,
        Err(_) => return 1,
    }}
    sup[1] = "fr-FR"
    sup[2] = "tr-TR"
    sup[3] = "ar-EG"
    sup[4] = "pl-PL"
    sup[5] = "ja-JP"
    let cfg = lookup::default_lookup_config("en-US")
    let mut acc: i64 = 0
    for i in 0..{n_bcp} {{
        pool p = StackPool::fixed(4096)
        let raw = if i % 4 == 0 {{
            "EN-us"
        }} else if i % 4 == 1 {{
            "fr-CA-u-ca-gregory"
        }} else if i % 4 == 2 {{
            "tr-TR"
        }} else {{
            "ar-Arab-EG"
        }}
        let c = match tag::canonicalize(mut p, raw) {{
            Ok(v) => v,
            Err(_) => return 2,
        }}
        let lk = match lookup::lookup_locale(mut p, c.canonical, sup, cfg) {{
            Ok(v) => v,
            Err(_) => return 3,
        }}
        acc += c.canonical.len + lk.resolved.len
    }}
    println(acc)
    0
}}
""",
            n_bcp,
            "#295",
        ),
        "p02_norm_ascii_fast": (
            f"""use std::unicode::norm

fn main() -> i64 ! IO {{
    let s = "The quick brown fox jumps over the lazy dog 0123456789"
    let mut acc: i64 = 0
    for i in 0..{n_norm_ascii} {{
        pool out = StackPool::fixed(512)
        pool tmp = StackPool::fixed(512)
        let res = match norm::nfc(mut out, mut tmp, s) {{
            Ok(v) => v,
            Err(_) => return 1,
        }}
        acc += res.len + (i % 2)
    }}
    println(acc)
    0
}}
""",
            n_norm_ascii,
            "#296",
        ),
        "p02_norm_mixed_nfc_nfd": (
            f"""use std::unicode::norm

fn main() -> i64 ! IO {{
    let decomp = "Cafe\\u{{0301}} re\\u{{0301}}sume\\u{{0301}} a\\u{{0323}}\\u{{0302}} I\\u{{0307}}stanbul \\u{{1100}}\\u{{1161}}\\u{{11a8}}"
    let mut acc: i64 = 0
    for i in 0..{n_norm_mix} {{
        pool out = StackPool::fixed(4096)
        pool tmp = StackPool::fixed(4096)
        let c = match norm::nfc(mut out, mut tmp, decomp) {{
            Ok(v) => v,
            Err(_) => return 1,
        }}
        let d = match norm::nfd(mut out, mut tmp, c) {{
            Ok(v) => v,
            Err(_) => return 2,
        }}
        acc += c.len + d.len
    }}
    println(acc)
    0
}}
""",
            n_norm_mix * 2,
            "#296",
        ),
        "p03_http_accept_lang": (
            f"""use std::i18n::http

fn main() -> i64 ! IO {{
    pool p = StackPool::fixed(4096)
    let mut sup = match p.try_alloc_slice[Str](6, "en-US") {{
        Ok(s) => s,
        Err(_) => return 1,
    }}
    sup[1] = "fr-FR"
    sup[2] = "tr-TR"
    sup[3] = "ar-EG"
    sup[4] = "pl-PL"
    sup[5] = "ja-JP"
    let mut hdrs = match p.try_alloc_slice[Str](1, "de-DE;q=0.9, fr-FR;q=0.8, en-US;q=0.7, *;q=0.1") {{
        Ok(s) => s,
        Err(_) => return 2,
    }}
    let cfg = http::default_negotiation_config("en-US")
    let mut acc: i64 = 0
    for i in 0..{n_http} {{
        if i % 2 == 0 {{
            hdrs[0] = "de-DE;q=0.9, fr-FR;q=0.8, en-US;q=0.7, *;q=0.1"
        }} else {{
            hdrs[0] = "en-US;q=0, pl-PL;q=0.9, ja-JP;q=0.5"
        }}
        let sel = match http::select_language_pure(hdrs, http::OverrideNone, sup, cfg) {{
            Ok(v) => v,
            Err(_) => return 3,
        }}
        acc += sel.supported_index + 1
    }}
    println(acc)
    0
}}
""",
            n_http,
            "#297",
        ),
        "p04_catalog_render_stub": (
            f"""use order_page
use std::i18n

fn main() -> i64 ! IO {{
    let stub = i18n::stub_provider()
    let cnt = match i18n::parse_decimal("2") {{ Ok(v) => v, Err(_) => return 1 }}
    let amt = match i18n::parse_decimal("1234.50") {{ Ok(v) => v, Err(_) => return 2 }}
    let eur = match i18n::currency_amount(amt, "EUR") {{ Ok(v) => v, Err(_) => return 3 }}
    let mut acc: i64 = 0
    for i in 0..{n_cat} {{
        pool p = StackPool::fixed(8192)
        let loc = if i % 3 == 0 {{ "en-US" }} else if i % 3 == 1 {{ "fr-FR" }} else {{ "pl-PL" }}
        let r = match order_page::msg_order_summary[i18n::StubProvider](mut p, stub, loc, cnt, eur) {{
            Ok(v) => v,
            Err(_) => return 4,
        }}
        acc += r.text.len
    }}
    println(acc)
    0
}}
""",
            n_cat,
            "#298",
        ),
        "p04_catalog_render_native": (
            f"""use order_page
use std::i18n
use std::i18n::native
use std::i18n::native_data

fn main() -> i64 ! IO {{
    let b = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(v) => v,
        Err(_) => return 1,
    }}
    let prov = match native::native_provider(b) {{ Ok(v) => v, Err(_) => return 2 }}
    let cnt = match i18n::parse_decimal("2") {{ Ok(v) => v, Err(_) => return 3 }}
    let amt = match i18n::parse_decimal("1234.50") {{ Ok(v) => v, Err(_) => return 4 }}
    let eur = match i18n::currency_amount(amt, "EUR") {{ Ok(v) => v, Err(_) => return 5 }}
    let mut acc: i64 = 0
    for i in 0..{n_cat} {{
        pool p = StackPool::fixed(8192)
        let loc = if i % 3 == 0 {{ "en-US" }} else if i % 3 == 1 {{ "fr-FR" }} else {{ "pl-PL" }}
        let r = match order_page::msg_order_summary[native::NativeProvider](mut p, prov, loc, cnt, eur) {{
            Ok(v) => v,
            Err(_) => return 6,
        }}
        acc += r.text.len
    }}
    println(acc)
    0
}}
""",
            n_cat,
            "#298+#302",
        ),
        "p05_web_hydration_json": (
            f"""use std::i18n::lookup
use std::i18n::provider
use std::i18n::web

fn main() -> i64 ! IO {{
    let caps = provider::ProviderCapabilities {{
        contract: provider::current_contract_version(),
        kind: provider::NativeProvider,
        flags: web::CAP_HOST_INTL_WEB,
        data_version: "48.0",
    }}
    let st = web::HydrationState {{
        contract: provider::current_contract_version(),
        catalog_id: "order_page",
        locale: "fr-FR",
        direction: lookup::DirLtr,
        calendar: "gregory",
        numbering_system: "latn",
        time_zone: "Europe/Paris",
        capabilities: caps,
        host_data_fingerprint: "cldr-48.0-tzdb-2026e",
        preserve_ssr_on_mismatch: true,
    }}
    let slots = web::HydrationSlots {{
        title: "Camille </script> & <Co>",
        plural: "2 articles",
        currency: "1\\u{{202f}}234,50\\u{{00a0}}€",
        date: "29 mars 2026, 03:30:00 UTC+2",
        reference: "9007199254740995",
    }}
    let mut acc: i64 = 0
    for i in 0..{n_web} {{
        pool p = StackPool::fixed(8192)
        let js = match web::serialize_hydration_json(mut p, st, slots) {{
            Ok(s) => s,
            Err(_) => return 1,
        }}
        let html = match web::render_page_html(mut p, st, slots) {{
            Ok(s) => s,
            Err(_) => return 2,
        }}
        acc += js.len + html.len + (i % 2)
    }}
    println(acc)
    0
}}
""",
            n_web,
            "#299",
        ),
        "n01_bundle_load_validate": (
            f"""use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::tz
use std::i18n::tz_data

fn main() -> i64 ! IO {{
    let cv = i18n::current_contract_version()
    let mut acc: i64 = 0
    for i in 0..{n_load} {{
        let cldr = match native::load_bundle(native_data::default_bundle_raw(), cv) {{
            Ok(b) => b,
            Err(_) => return 1,
        }}
        let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {{
            Ok(b) => b,
            Err(_) => return 2,
        }}
        acc += cldr.locale_count + tzb.zone_count
    }}
    println(acc)
    0
}}
""",
            n_load,
            "#301+#303",
        ),
        "n02_decimal_currency_plurals": (
            f"""use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider

fn main() -> i64 ! IO {{
    let b = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(v) => v,
        Err(_) => return 1,
    }}
    let prov = match native::native_provider(b) {{ Ok(v) => v, Err(_) => return 2 }}
    let amt = match i18n::parse_decimal("12345.675") {{ Ok(v) => v, Err(_) => return 3 }}
    let eur = match i18n::currency_amount(amt, "EUR") {{ Ok(v) => v, Err(_) => return 4 }}
    let egp = match i18n::currency_amount(amt, "EGP") {{ Ok(v) => v, Err(_) => return 5 }}
    let pln = match i18n::currency_amount(amt, "PLN") {{ Ok(v) => v, Err(_) => return 6 }}
    let copts = i18n::default_currency_options()
    let dopts = i18n::default_decimal_options()
    let mut acc: i64 = 0
    for i in 0..{n_num} {{
        pool p = StackPool::fixed(4096)
        let s1 = match prov.format_currency(mut p, "fr-FR", eur, copts) {{ Ok(s) => s, Err(_) => return 7 }}
        let s2 = match prov.format_currency(mut p, "ar-EG", egp, copts) {{ Ok(s) => s, Err(_) => return 8 }}
        let s3 = match prov.format_currency(mut p, "pl-PL", pln, copts) {{ Ok(s) => s, Err(_) => return 9 }}
        let s4 = match prov.format_decimal(mut p, "tr-TR", amt, dopts) {{ Ok(s) => s, Err(_) => return 10 }}
        let ops = i18n::plural_operands_from_i64(i % 25)
        let cat = match prov.select_plural("ar-EG", provider::Cardinal, ops) {{ Ok(c) => i18n::plural_category_name(c), Err(_) => return 11 }}
        acc += s1.len + s2.len + s3.len + s4.len + cat.len
    }}
    println(acc)
    0
}}
""",
            n_num * 5,
            "#302",
        ),
        "n03_tz_resolve_instant": (
            f"""use std::i18n::tz
use std::i18n::tz_data
use std::time

fn main() -> i64 ! IO {{
    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {{
        Ok(b) => b,
        Err(_) => return 1,
    }}
    let prov = tz::tz_provider(tzb)
    let mut acc: i64 = 0
    for i in 0..{n_tz_inst} {{
        let zone = if i % 5 == 0 {{
            "America/New_York"
        }} else if i % 5 == 1 {{
            "Europe/Paris"
        }} else if i % 5 == 2 {{
            "Asia/Tokyo"
        }} else if i % 5 == 3 {{
            "Australia/Lord_Howe"
        }} else {{
            "Asia/Kathmandu"
        }}
        let inst = time::SystemTime {{ secs: 1772955005 + (i % 86400) * 17, nanos: 123456 }}
        let zi = match tz::resolve_instant(prov, zone, inst) {{
            Ok(v) => v,
            Err(_) => return 2,
        }}
        acc += zi.offset_secs + (zi.date.day as i64)
    }}
    println(acc)
    0
}}
""",
            n_tz_inst,
            "#303",
        ),
        "n03_tz_resolve_local": (
            f"""use std::i18n::tz
use std::i18n::tz_data
use std::time

fn main() -> i64 ! IO {{
    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {{
        Ok(b) => b,
        Err(_) => return 1,
    }}
    let prov = tz::tz_provider(tzb)
    let overlap = tz::LocalDateTime {{
        date: time::Date {{ year: 2026, month: 11, day: 1 }},
        time: time::TimeOfDay {{ hour: 1, minute: 30, second: 0, nanos: 0 }},
    }}
    let gap = tz::LocalDateTime {{
        date: time::Date {{ year: 2026, month: 3, day: 8 }},
        time: time::TimeOfDay {{ hour: 2, minute: 30, second: 0, nanos: 0 }},
    }}
    let mut acc: i64 = 0
    for i in 0..{n_tz_loc} {{
        let r1 = match tz::disambiguate_local(prov, "America/New_York", overlap, tz::DisambiguateEarlier) {{
            Ok(v) => v.offset_secs,
            Err(_) => return 2,
        }}
        let r2 = match tz::disambiguate_local(prov, "America/New_York", gap, tz::DisambiguateCompatible) {{
            Ok(v) => v.offset_secs,
            Err(_) => return 3,
        }}
        acc += r1 + r2
    }}
    println(acc)
    0
}}
""",
            n_tz_loc * 2,
            "#303",
        ),
        "n04_date_format_uncached": (
            f"""use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::i18n::tz
use std::i18n::tz_data
use std::time

fn main() -> i64 ! IO {{
    let cldr = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(b) => b,
        Err(_) => return 1,
    }}
    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {{
        Ok(b) => b,
        Err(_) => return 2,
    }}
    let prov = match native::native_provider_with_tz(cldr, tz::tz_provider(tzb)) {{
        Ok(p) => p,
        Err(_) => return 3,
    }}
    let mut dopts = provider::default_date_options()
    dopts.date_style = provider::DateStyleMedium
    dopts.time_style = provider::TimeStyleLong
    dopts.time_zone_name = provider::TzNameNone
    let mut acc: i64 = 0
    for i in 0..{n_date} {{
        pool p = StackPool::fixed(4096)
        let loc = if i % 6 == 0 {{ "en-US" }} else if i % 6 == 1 {{ "fr-FR" }} else if i % 6 == 2 {{ "tr-TR" }} else if i % 6 == 3 {{ "ar-EG" }} else if i % 6 == 4 {{ "pl-PL" }} else {{ "ja-JP" }}
        let zn = if i % 6 == 0 {{ "America/New_York" }} else if i % 6 == 1 {{ "Europe/Paris" }} else if i % 6 == 2 {{ "Europe/Istanbul" }} else if i % 6 == 3 {{ "Africa/Cairo" }} else if i % 6 == 4 {{ "Europe/Warsaw" }} else {{ "Asia/Tokyo" }}
        let inst = time::SystemTime {{ secs: 1772955005 + (i % 60), nanos: 0 }}
        let res = match native::format_instant(prov, mut p, loc, inst, zn, dopts) {{
            Ok(r) => r,
            Err(_) => return 4,
        }}
        acc += res.text.len
    }}
    println(acc)
    0
}}
""",
            n_date,
            "#304",
        ),
        "n04_date_format_cached": (
            f"""use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::i18n::tz
use std::i18n::tz_data
use std::time

fn main() -> i64 ! IO {{
    let cldr = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(b) => b,
        Err(_) => return 1,
    }}
    let tzb = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {{
        Ok(b) => b,
        Err(_) => return 2,
    }}
    let prov = match native::native_provider_with_tz(cldr, tz::tz_provider(tzb)) {{
        Ok(p) => p,
        Err(_) => return 3,
    }}
    let mut cache = match native::date_pattern_cache(8) {{
        Ok(c) => c,
        Err(_) => return 4,
    }}
    let mut dopts = provider::default_date_options()
    dopts.date_style = provider::DateStyleMedium
    dopts.time_style = provider::TimeStyleLong
    dopts.time_zone_name = provider::TzNameNone
    let mut acc: i64 = 0
    for i in 0..{n_date} {{
        pool p = StackPool::fixed(4096)
        let loc = if i % 6 == 0 {{ "en-US" }} else if i % 6 == 1 {{ "fr-FR" }} else if i % 6 == 2 {{ "tr-TR" }} else if i % 6 == 3 {{ "ar-EG" }} else if i % 6 == 4 {{ "pl-PL" }} else {{ "ja-JP" }}
        let zn = if i % 6 == 0 {{ "America/New_York" }} else if i % 6 == 1 {{ "Europe/Paris" }} else if i % 6 == 2 {{ "Europe/Istanbul" }} else if i % 6 == 3 {{ "Africa/Cairo" }} else if i % 6 == 4 {{ "Europe/Warsaw" }} else {{ "Asia/Tokyo" }}
        let inst = time::SystemTime {{ secs: 1772955005 + (i % 60), nanos: 0 }}
        let res = match native::format_instant_cached(prov, mut cache, mut p, loc, inst, zn, dopts) {{
            Ok(r) => r,
            Err(_) => return 5,
        }}
        acc += res.text.len
    }}
    println(acc)
    0
}}
""",
            n_date,
            "#304",
        ),
        "n05_locale_casing": (
            f"""use std::i18n
use std::i18n::native
use std::i18n::native_data

fn main() -> i64 ! IO {{
    let b = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(v) => v,
        Err(_) => return 1,
    }}
    let prov = match native::native_provider(b) {{ Ok(v) => v, Err(_) => return 2 }}
    let mut acc: i64 = 0
    for i in 0..{n_case} {{
        pool p = StackPool::fixed(1024)
        let u1 = match native::to_uppercase_locale(prov, mut p, "tr-TR", "istanbul ısparta") {{ Ok(s) => s, Err(_) => return 3 }}
        let l1 = match native::to_lowercase_locale(prov, mut p, "tr-TR", "İSTANBUL ISPARTA") {{ Ok(s) => s, Err(_) => return 4 }}
        let u2 = match native::to_uppercase_locale(prov, mut p, "en-US", "straße ﬁle") {{ Ok(s) => s, Err(_) => return 5 }}
        let l2 = match native::to_lowercase_locale(prov, mut p, "en-US", "ΟΔΥΣΣΕΥΣ") {{ Ok(s) => s, Err(_) => return 6 }}
        acc += u1.len + l1.len + u2.len + l2.len
    }}
    println(acc)
    0
}}
""",
            n_case * 4,
            "#305",
        ),
        "n05_collation_direct_100": (
            f"""use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::slice

{word_fn}

fn main() -> i64 ! IO {{
    let b = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(v) => v,
        Err(_) => return 1,
    }}
    let prov = match native::native_provider(b) {{ Ok(v) => v, Err(_) => return 2 }}
    let opts = provider::default_collation_options()
    let mut acc: i64 = 0
    for _r in 0..{n_coll_rounds} {{
        pool wp = StackPool::fixed(8192)
        let mut arr = match wp.try_alloc_slice[Str](100, "") {{ Ok(s) => s, Err(_) => return 3 }}
        for i in 0..100 {{
            arr[i] = word_at(i)
        }}
        // Insertion sort using direct compare_strings.
        for i in 1..100 {{
            let key = arr[i]
            let mut j = i - 1
            while j >= 0 {{
                let is_gt = match prov.compare_strings("tr-TR", arr[j], key, opts) {{
                    Ok(slice::Greater) => true,
                    Ok(_) => false,
                    Err(_) => return 4,
                }}
                if is_gt {{
                    arr[j + 1] = arr[j]
                    j -= 1
                }} else {{
                    break
                }}
            }}
            arr[j + 1] = key
        }}
        acc += arr[0].len + arr[50].len + arr[99].len
    }}
    println(acc)
    0
}}
""",
            n_coll_rounds * 100,
            "#305",
        ),
        "n05_collation_sort_keys_100": (
            f"""use std::i18n
use std::i18n::collation
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::slice

{word_fn}

fn main() -> i64 ! IO {{
    let b = match native::load_bundle(native_data::default_bundle_raw(), i18n::current_contract_version()) {{
        Ok(v) => v,
        Err(_) => return 1,
    }}
    let prov = match native::native_provider(b) {{ Ok(v) => v, Err(_) => return 2 }}
    let opts = provider::default_collation_options()
    let mut acc: i64 = 0
    for _r in 0..{n_coll_rounds} {{
        pool kp = StackPool::fixed(65536)
        let first_k = match native::build_sort_key(prov, mut kp, "tr-TR", word_at(0), opts) {{
            Ok(k) => k,
            Err(_) => return 3,
        }}
        let mut keys = match kp.try_alloc_slice[collation::SortKey](100, first_k) {{ Ok(s) => s, Err(_) => return 4 }}
        let mut words = match kp.try_alloc_slice[Str](100, "") {{ Ok(s) => s, Err(_) => return 5 }}
        words[0] = word_at(0)
        let mut total_key_bytes: i64 = first_k.bytes.len
        for i in 1..100 {{
            let w = word_at(i)
            words[i] = w
            let k = match native::build_sort_key(prov, mut kp, "tr-TR", w, opts) {{
                Ok(v) => v,
                Err(_) => return 6,
            }}
            total_key_bytes += k.bytes.len
            keys[i] = k
        }}
        // Insertion sort using precomputed reusable SortKeys!
        for i in 1..100 {{
            let k_cur = keys[i]
            let w_cur = words[i]
            let mut j = i - 1
            while j >= 0 {{
                let is_gt = match collation::compare_sort_keys(keys[j], k_cur) {{
                    Ok(slice::Greater) => true,
                    Ok(_) => false,
                    Err(_) => return 7,
                }}
                if is_gt {{
                    keys[j + 1] = keys[j]
                    words[j + 1] = words[j]
                    j -= 1
                }} else {{
                    break
                }}
            }}
            keys[j + 1] = k_cur
            words[j + 1] = w_cur
        }}
        acc += words[0].len + words[50].len + words[99].len + total_key_bytes
    }}
    println(acc)
    0
}}
""",
            n_coll_rounds * 100,
            "#305",
        ),
    }


def measure_footprint_ladder(trout_bin: Path, rt_archive: Path, scratch: Path) -> dict[str, Any]:
    """Measure zero-provider, disabled, portable-only, 1-locale, 6-locale numbers, and full 6-locale+10-zone builds."""
    en_dec_path = scratch / "en_dec.trld"
    six_num_path = scratch / "six_num.trld"
    subprocess.run(
        [sys.executable, str(REPO / "ci/generate-cldr-data.py"), "--locales", "en-US", "--features", "decimals", "--emit-bundle", str(en_dec_path)],
        check=True,
        capture_output=True,
    )
    subprocess.run(
        [sys.executable, str(REPO / "ci/generate-cldr-data.py"), "--features", "decimals,currency,plurals", "--emit-bundle", str(six_num_path)],
        check=True,
        capture_output=True,
    )

    def esc(p: Path) -> str:
        return p.read_text(encoding="utf-8").replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")

    en_esc = esc(en_dec_path)
    six_esc = esc(six_num_path)
    profiles: dict[str, tuple[str, int]] = {
        "zero_providers": ("fn main() -> i64 {\n    0\n}\n", 0),
        "native_disabled_control": (
            """use std::i18n::native
use std::i18n::provider
fn main() -> i64 {
    let prov = native::native_provider_disabled()
    match prov.compare_strings("en-US", "a", "b", provider::default_collation_options()) {
        Err(provider::UnsupportedFeature) => 0,
        _ => 1,
    }
}
""",
            0,
        ),
        "portable_292_only": (
            """use std::i18n
fn main() -> i64 {
    let stub = i18n::stub_provider()
    pool p = StackPool::fixed(4096)
    let amt = match i18n::parse_decimal("1234.50") { Ok(v) => v, Err(_) => return 1 }
    let money = match i18n::currency_amount(amt, "EUR") { Ok(v) => v, Err(_) => return 2 }
    match stub.format_currency(mut p, "fr-FR", money, i18n::default_currency_options()) {
        Ok(s) => if s.len > 0 { 0 } else { 3 },
        Err(_) => 4,
    }
}
""",
            0,
        ),
        "native_1loc_decimals": (
            f"""use std::i18n
use std::i18n::native
fn main() -> i64 {{
    let b = match native::load_bundle("{en_esc}", i18n::current_contract_version()) {{ Ok(v) => v, Err(_) => return 1 }}
    let prov = match native::native_provider(b) {{ Ok(v) => v, Err(_) => return 2 }}
    pool p = StackPool::fixed(4096)
    let amt = match i18n::parse_decimal("1234.50") {{ Ok(v) => v, Err(_) => return 3 }}
    match prov.format_decimal(mut p, "en-US", amt, i18n::default_decimal_options()) {{
        Ok(s) => if s == "1,234.5" {{ 0 }} else {{ 4 }},
        Err(_) => 5,
    }}
}}
""",
            en_dec_path.stat().st_size,
        ),
        "native_6loc_numbers": (
            f"""use std::i18n
use std::i18n::native
fn main() -> i64 {{
    let b = match native::load_bundle("{six_esc}", i18n::current_contract_version()) {{ Ok(v) => v, Err(_) => return 1 }}
    let prov = match native::native_provider(b) {{ Ok(v) => v, Err(_) => return 2 }}
    pool p = StackPool::fixed(4096)
    let amt = match i18n::parse_decimal("1234.50") {{ Ok(v) => v, Err(_) => return 3 }}
    let eur = match i18n::currency_amount(amt, "EUR") {{ Ok(v) => v, Err(_) => return 4 }}
    match prov.format_currency(mut p, "fr-FR", eur, i18n::default_currency_options()) {{
        Ok(s) => if s.len > 0 {{ 0 }} else {{ 5 }},
        Err(_) => 6,
    }}
}}
""",
            six_num_path.stat().st_size,
        ),
        "native_6loc_full_10zone": (
            (REPO / "examples/runnable/i18n_native_showcase.tr").read_text(encoding="utf-8"),
            7613 + 15607,
        ),
    }

    env = os.environ.copy()
    env["TROUT_BIN"] = str(trout_bin)
    env["TROUT_RT_ARCHIVE"] = str(rt_archive)
    out: dict[str, Any] = {}
    for name, (src, rodata_bytes) in profiles.items():
        tr = scratch / f"fp_{name}.tr"
        tr.write_text(src, encoding="utf-8")
        cache = scratch / f"cache_fp_{name}"
        cache.mkdir(parents=True, exist_ok=True)
        env["TROUT_CACHE_DIR"] = str(cache)

        chk = db.measure_command([str(trout_bin), "check", str(tr)], cwd=scratch, env=env)
        if chk["returncode"] != 0:
            raise RuntimeError(f"check failed for {name}: {chk['stderr']}")
        ver = db.measure_command([str(trout_bin), "verify", "--strict", str(tr)], cwd=scratch, env=env)
        if ver["returncode"] != 0:
            raise RuntimeError(f"verify failed for {name}: {ver['stderr']}")

        exe = scratch / f"fp_{name}.bin"
        cold = build_trout_binary(trout_bin, rt_archive, tr, exe, ["--bin", "--release"], cache)
        warm = build_trout_binary(trout_bin, rt_archive, tr, exe, ["--bin", "--release"], cache)
        run_m = db.measure_command([str(exe)], cwd=scratch)
        if run_m["returncode"] != 0:
            raise RuntimeError(f"footprint binary {name} exited {run_m['exit_code']}")

        out[name] = {
            "rodata_bundle_bytes": rodata_bytes,
            "release_bytes": cold["raw_bytes"],
            "stripped_bytes": cold["stripped_bytes"],
            "check_ms": round(chk["wall_ms"], 2),
            "verify_ms": round(ver["wall_ms"], 2),
            "cold_build_ms": cold["build_ms"],
            "warm_build_ms": warm["build_ms"],
            "startup_ms": round(run_m["wall_ms"], 3),
            "peak_rss_kib": run_m["maxrss_kib"],
        }
    return out


def measure_generators(trials: int, warmup: int) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for name, script in [
        ("cldr_check", [sys.executable, str(REPO / "ci/generate-cldr-data.py"), "--check"]),
        ("tzdb_check", [sys.executable, str(REPO / "ci/generate-tzdb-data.py"), "--check"]),
    ]:
        for _ in range(warmup):
            m = db.measure_command(script, cwd=REPO)
            if m["returncode"] != 0:
                raise RuntimeError(f"{name} warmup failed: {m['stderr']}")
        ms: list[float] = []
        rss: list[int] = []
        for _ in range(trials):
            m = db.measure_command(script, cwd=REPO)
            if m["returncode"] != 0:
                raise RuntimeError(f"{name} failed: {m['stderr']}")
            ms.append(m["wall_ms"])
            rss.append(m["maxrss_kib"])
        out[name] = summarize_samples(ms, rss, 1)
    return out


def measure_node_icu_reference(trials: int, warmup: int, scale: int) -> dict[str, Any]:
    if not shutil.which("node"):
        return {"available": False}
    n_num = 1_000 * scale
    n_date = 500 * scale
    n_coll_rounds = 4 * scale
    js = r"""
import path from "node:path";
import { pathToFileURL } from "node:url";
const root = process.argv[2];
const mode = process.argv[3];
const iters = Number(process.argv[4]);
const mod = await import(pathToFileURL(path.join(root, "web/trout-i18n-intl.mjs")).href);
const adapter = mod.createHostIntlAdapter();

if (mode === "numbers") {
  const cFr = adapter.createRequestContext({ locale: "fr-FR", timeZone: "Europe/Paris", calendar: "gregory" });
  const cAr = adapter.createRequestContext({ locale: "ar-EG", timeZone: "Africa/Cairo", calendar: "gregory", numberingSystem: "arab" });
  const cPl = adapter.createRequestContext({ locale: "pl-PL", timeZone: "Europe/Warsaw", calendar: "gregory" });
  const cTr = adapter.createRequestContext({ locale: "tr-TR", timeZone: "Europe/Istanbul", calendar: "gregory" });
  let acc = 0;
  for (let i = 0; i < iters; i++) {
    acc += adapter.formatCurrency(cFr, "12345.675", "EUR").length;
    acc += adapter.formatCurrency(cAr, "12345.675", "EGP").length;
    acc += adapter.formatCurrency(cPl, "12345.675", "PLN").length;
    acc += adapter.formatDecimal(cTr, "12345.675").length;
    acc += adapter.selectPlural(cAr, "cardinal", String(i % 25)).length;
  }
  console.log(acc);
} else if (mode === "dates") {
  const specs = [
    ["en-US", "America/New_York"],
    ["fr-FR", "Europe/Paris"],
    ["tr-TR", "Europe/Istanbul"],
    ["ar-EG", "Africa/Cairo"],
    ["pl-PL", "Europe/Warsaw"],
    ["ja-JP", "Asia/Tokyo"],
  ];
  const ctxs = specs.map(([l, z]) => adapter.createRequestContext({ locale: l, timeZone: z, calendar: "gregory" }));
  let acc = 0;
  for (let i = 0; i < iters; i++) {
    const ctx = ctxs[i % 6];
    const dt = new Date((1772955005 + (i % 60)) * 1000);
    acc += adapter.formatDate(ctx, dt).length;
  }
  console.log(acc);
} else if (mode === "collation") {
  const words = [
    "café", "cafe\u0301", "CAFE", "cote", "coté", "côte", "côté",
    "istanbul", "ısparta", "İSTANBUL", "ISPARTA", "çay", "dag", "ğ", "şeker", "üzüm",
    "a", "ą", "ć", "ę", "ł", "ń", "ó", "ś", "ź", "ż",
    "ss", "SS", "ß", "straße", "file1", "file2", "file02", "file10", "file20", "file100",
    "a-b", "ab", "b", "B", "á", "Á", "c", "ch", "d", "e", "f", "g", "h", "i",
    "أ", "ب", "ت", "ث", "ج", "ح", "خ", "د", "ذ", "ر", "ز", "س", "ش", "ص", "ض", "ط",
    "ظ", "ع", "غ", "ف", "ق", "ك", "ل", "م", "ن", "ه", "و", "ي",
    "あ", "い", "う", "え", "お", "か", "が", "き", "さ", "た", "な", "は", "ま", "や", "ら", "わ",
    "alpha", "beta", "gamma", "delta", "epsilon", "zeta",
  ];
  const coll = new Intl.Collator("tr-TR");
  let acc = 0;
  for (let r = 0; r < iters; r++) {
    const arr = words.slice();
    for (let i = 1; i < arr.length; i++) {
      const key = arr[i];
      let j = i - 1;
      while (j >= 0 && coll.compare(arr[j], key) > 0) {
        arr[j + 1] = arr[j];
        j--;
      }
      arr[j + 1] = key;
    }
    acc += arr[0].length + arr[50].length + arr[99].length;
  }
  console.log(acc);
}
"""
    results: dict[str, Any] = {"available": True}
    with tempfile.TemporaryDirectory(prefix="trout_i18n_node_ref_") as tmp:
        script = Path(tmp) / "ref.mjs"
        script.write_text(js, encoding="utf-8")
        for mode, iters, ops in [
            ("numbers", n_num, n_num * 5),
            ("dates", n_date, n_date),
            ("collation", n_coll_rounds, n_coll_rounds * 100),
        ]:
            cmd = ["node", str(script), str(REPO), mode, str(iters)]
            for _ in range(warmup):
                m = db.measure_command(cmd, cwd=REPO)
                if m["returncode"] != 0:
                    raise RuntimeError(f"node ref {mode} warmup failed: {m['stderr']}")
            ms: list[float] = []
            rss: list[int] = []
            out_s = ""
            for _ in range(trials):
                m = db.measure_command(cmd, cwd=REPO)
                if m["returncode"] != 0:
                    raise RuntimeError(f"node ref {mode} failed: {m['stderr']}")
                out_s = m["stdout"].strip()
                ms.append(m["wall_ms"])
                rss.append(m["maxrss_kib"])
            summary = summarize_samples(ms, rss, ops)
            summary["stdout"] = out_s
            results[mode] = summary
    return results


def compare_reports(base_controls: dict[str, Any], cand_controls: dict[str, Any]) -> dict[str, Any]:
    comparisons: dict[str, Any] = {}
    overall = "pass"
    for backend in sorted(set(base_controls.keys()) & set(cand_controls.keys())):
        b_map = base_controls[backend]
        c_map = cand_controls[backend]
        backend_cmp: dict[str, Any] = {}
        for name in sorted(set(b_map.keys()) & set(c_map.keys())):
            b_entry = b_map[name]
            c_entry = c_map[name]
            if b_entry["stdout"] != c_entry["stdout"]:
                raise RuntimeError(
                    f"stdout mismatch on {backend}/{name}: base={b_entry['stdout']!r} cand={c_entry['stdout']!r}"
                )
            med_ci = conc.paired_delta_ci95(b_entry["samples_ms"], c_entry["samples_ms"], stat="median")
            p95_ci = conc.paired_delta_ci95(b_entry["samples_ms"], c_entry["samples_ms"], stat="p95")
            verdict, detail = conc.classify_gate(med_ci, p95_ci, median_limit_pct=2.0, p95_limit_pct=5.0)
            if verdict == "regression":
                overall = "regression"
            elif verdict == "inconclusive" and overall == "pass":
                overall = "inconclusive"
            backend_cmp[name] = {
                "verdict": verdict,
                "detail": detail,
                "base_median_ms": b_entry["median_ms"],
                "cand_median_ms": c_entry["median_ms"],
                "base_p95_ms": b_entry["p95_ms"],
                "cand_p95_ms": c_entry["p95_ms"],
                "median_ci95": med_ci,
                "p95_ci95": p95_ci,
                "base_stripped_bytes": b_entry["build"]["stripped_bytes"],
                "cand_stripped_bytes": c_entry["build"]["stripped_bytes"],
                "stripped_bytes_delta": c_entry["build"]["stripped_bytes"] - b_entry["build"]["stripped_bytes"],
                "base_peak_rss_kib": b_entry["peak_rss_kib"],
                "cand_peak_rss_kib": c_entry["peak_rss_kib"],
            }
        comparisons[backend] = backend_cmp
    return {"overall_verdict": overall, "backends": comparisons}


def write_json(path: Path, payload: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(payload, indent=2, ensure_ascii=False) + "\n"
    if path.suffix == ".gz":
        with gzip.open(path, "wt", encoding="utf-8") as fh:
            fh.write(text)
    else:
        path.write_text(text, encoding="utf-8")


def read_json(path: Path) -> dict[str, Any]:
    if path.suffix == ".gz":
        with gzip.open(path, "rt", encoding="utf-8") as fh:
            return json.load(fh)
    return json.loads(path.read_text(encoding="utf-8"))


def run_ab_or_capture(args: argparse.Namespace) -> int:
    cfg = SUITES[args.suite]
    trials = args.trials if args.trials is not None else cfg["trials"]
    warmup = args.warmup if args.warmup is not None else cfg["warmup"]
    scale = args.scale if args.scale is not None else cfg["scale"]
    backends = [b.strip() for b in args.backends.split(",") if b.strip()]

    cand_bin = Path(args.cand_trout).resolve()
    cand_rt = Path(args.cand_rt).resolve()
    is_ab = args.mode == "ab"
    base_bin = Path(args.base_trout).resolve() if is_ab else None
    base_rt = Path(args.base_rt).resolve() if is_ab else None
    base_repo = Path(args.base_repo).resolve() if (is_ab and args.base_repo) else REPO

    with tempfile.TemporaryDirectory(prefix="trout_i18n_bench_") as tmp:
        scratch = Path(tmp)
        ctrl_sources = protected_control_sources(scale)
        series_sources = i18n_series_sources(scale, scratch, cand_bin)

        base_controls: dict[str, dict[str, Any]] = {}
        cand_controls: dict[str, dict[str, Any]] = {}
        series_results: dict[str, dict[str, Any]] = {}

        for backend in backends:
            flags = BACKENDS[backend]
            cand_controls[backend] = {}
            if is_ab:
                base_controls[backend] = {}
            series_results[backend] = {}

            # 1. Protected controls (paired AB/BA when mode == ab).
            for name, (src, ops) in ctrl_sources.items():
                tr = scratch / f"ctrl_{name}.tr"
                tr.write_text(src, encoding="utf-8")
                c_cache = scratch / f"cache_cand_{backend}_{name}"
                c_cache.mkdir(parents=True, exist_ok=True)
                c_exe = scratch / f"cand_{backend}_{name}.bin"
                c_build = build_trout_binary(cand_bin, cand_rt, tr, c_exe, flags, c_cache)
                if is_ab:
                    assert base_bin is not None and base_rt is not None
                    b_cache = scratch / f"cache_base_{backend}_{name}"
                    b_cache.mkdir(parents=True, exist_ok=True)
                    b_exe = scratch / f"base_{backend}_{name}.bin"
                    b_build = build_trout_binary(base_bin, base_rt, tr, b_exe, flags, b_cache)
                    b_run, c_run = run_paired_binary_trials(
                        b_exe, c_exe, warmup=warmup, trials=trials, ops_per_run=ops
                    )
                    b_run["build"] = b_build
                    c_run["build"] = c_build
                    base_controls[backend][name] = b_run
                    cand_controls[backend][name] = c_run
                else:
                    c_run = run_binary_trials(c_exe, warmup=warmup, trials=trials, ops_per_run=ops)
                    c_run["build"] = c_build
                    cand_controls[backend][name] = c_run

            # 2. New #295-#306 i18n series workloads on candidate toolchain.
            for name, (src, ops, issue) in series_sources.items():
                tr = scratch / f"series_{name}.tr"
                tr.write_text(src, encoding="utf-8")
                c_cache = scratch / f"cache_series_{backend}_{name}"
                c_cache.mkdir(parents=True, exist_ok=True)
                c_exe = scratch / f"series_{backend}_{name}.bin"
                c_build = build_trout_binary(cand_bin, cand_rt, tr, c_exe, flags, c_cache)
                c_run = run_binary_trials(c_exe, warmup=warmup, trials=trials, ops_per_run=ops)
                c_run["build"] = c_build
                c_run["issue"] = issue
                series_results[backend][name] = c_run

        footprint = measure_footprint_ladder(cand_bin, cand_rt, scratch)
        generators = measure_generators(min(trials, 10), min(warmup, 2))
        node_ref = measure_node_icu_reference(trials, warmup, scale)

    report: dict[str, Any] = {
        "schema": SCHEMA,
        "schema_version": SCHEMA_VERSION,
        "mode": args.mode,
        "suite": args.suite,
        "trials": trials,
        "warmup": warmup,
        "scale": scale,
        "backends": backends,
        "candidate_provenance": collect_provenance(cand_bin, cand_rt, REPO),
        "protected_controls": cand_controls,
        "i18n_series_baselines": series_results,
        "footprint_ladder": footprint,
        "offline_generators": generators,
        "node_icu_reference": node_ref,
        "target_outcomes": {
            "x86_64-unknown-linux-gnu": "measured",
            "aarch64-apple-darwin": "excluded_no_runner",
            "x86_64-pc-windows-msvc": "excluded_no_runner",
        },
    }

    exit_code = 0
    if is_ab:
        assert base_bin is not None and base_rt is not None
        report["baseline_provenance"] = collect_provenance(base_bin, base_rt, base_repo)
        report["baseline_protected_controls"] = base_controls
        cmp_res = compare_reports(base_controls, cand_controls)
        report["ab_comparison"] = cmp_res
        if args.strict_gate:
            if cmp_res["overall_verdict"] == "regression":
                exit_code = 1
            elif cmp_res["overall_verdict"] == "inconclusive":
                exit_code = 3

    if args.out:
        write_json(Path(args.out), report)
        print(f"Wrote {args.out}")

    # Concise stdout summary
    print(f"i18n_bench [{args.mode}/{args.suite}] trials={trials} warmup={warmup} backends={','.join(backends)}")
    if is_ab:
        ab = report["ab_comparison"]
        print(f"Protected controls overall verdict: {ab['overall_verdict']}")
        for backend, bmap in ab["backends"].items():
            for name, item in bmap.items():
                print(
                    f"  [{backend:9s}] {name:26s} base={item['base_median_ms']:7.2f}ms "
                    f"cand={item['cand_median_ms']:7.2f}ms delta={item['median_ci95']['delta_pct']:+6.2f}% "
                    f"CI=[{item['median_ci95']['ci95_low_pct']:+.2f}%,{item['median_ci95']['ci95_high_pct']:+.2f}%] "
                    f"size_d={item['stripped_bytes_delta']:+d}B -> {item['verdict']}"
                )
    return exit_code


def main() -> int:
    parser = argparse.ArgumentParser(description="Trout #292/#294 i18n benchmark and A/B gate")
    sub = parser.add_subparsers(dest="mode", required=True)

    def add_common(p: argparse.ArgumentParser, default_suite: str) -> None:
        p.add_argument("--suite", choices=list(SUITES.keys()), default=default_suite)
        p.add_argument("--trials", type=int, default=None)
        p.add_argument("--warmup", type=int, default=None)
        p.add_argument("--scale", type=int, default=None)
        p.add_argument("--backends", default="cranelift,llvm")
        p.add_argument("--cand-trout", default=str(REPO / "target/release/trout"))
        p.add_argument("--cand-rt", default=str(REPO / "target/runtime/libtrout_rt.a"))
        p.add_argument("--out", default=None)
        p.add_argument("--strict-gate", action="store_true")

    p_smoke = sub.add_parser("smoke", help="Fast functional & plumbing smoke benchmark")
    add_common(p_smoke, "smoke")

    p_cap = sub.add_parser("capture", help="Controlled single-toolchain benchmark capture")
    add_common(p_cap, "controlled")

    p_ab = sub.add_parser("ab", help="Alternating paired AB/BA capture against pre-series baseline")
    add_common(p_ab, "controlled")
    p_ab.add_argument("--base-trout", required=True)
    p_ab.add_argument("--base-rt", required=True)
    p_ab.add_argument("--base-repo", default=None)

    p_cmp = sub.add_parser("compare", help="Re-evaluate two saved capture reports")
    p_cmp.add_argument("base_json")
    p_cmp.add_argument("cand_json")
    p_cmp.add_argument("--strict-gate", action="store_true")

    args = parser.parse_args()
    if args.mode == "compare":
        b = read_json(Path(args.base_json))
        c = read_json(Path(args.cand_json))
        if b.get("schema") != SCHEMA or c.get("schema") != SCHEMA:
            print("error: incompatible benchmark report schema", file=sys.stderr)
            return 2
        if b["candidate_provenance"]["arch"] != c["candidate_provenance"]["arch"]:
            print("error: incompatible host architecture between reports", file=sys.stderr)
            return 2
        res = compare_reports(b["protected_controls"], c["protected_controls"])
        print(json.dumps(res, indent=2))
        if args.strict_gate:
            if res["overall_verdict"] == "regression":
                return 1
            if res["overall_verdict"] == "inconclusive":
                return 3
        return 0

    return run_ab_or_capture(args)


if __name__ == "__main__":
    raise SystemExit(main())
