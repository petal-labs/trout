#!/usr/bin/env python3
"""Reproducible cross-language benchmark harness comparing Trout, Rust, and Blood.

Measures:
  1. Runtime performance (interleaved wall-clock min/median/p95 + peak RSS)
     with strict stdout checksum parity across all enabled toolchains.
  2. Binary sizes (raw, stripped, size-optimized, and ELF section breakdown).
  3. Compile latency across dev and release profiles.
  4. ISA-normalized comparisons on x86-64 (generic x86-64-v1 vs x86-64-v3 AVX2/FMA).

Example usage:
  python3 benchmarks/run.py --runs 7 --warmup 2
  python3 benchmarks/run.py --langs trout,rust --only matmul_f64,sieve
  python3 benchmarks/run.py --compare baseline.json after_tier1.json
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Callable

if __package__:
    from . import windows_host
else:
    import windows_host

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent
OUT = ROOT / "out"

SIZE_ONLY_BENCHMARKS = ["noop", "hello"]

COMPUTE_BENCHMARKS = [
    "fib_rec",
    "sieve",
    "matmul_f64",
    "prefix_dot",
    "fnv1a_64",
]

STDLIB_BENCHMARKS = [
    "sort_i64",
    "hashmap_i64",
    "hashmap_rand_i64",
    "crc32_4mb",
    "sha256_4mb",
    "json_parse",
]

ALL_BENCHMARKS = SIZE_ONLY_BENCHMARKS + COMPUTE_BENCHMARKS + STDLIB_BENCHMARKS


def is_x86_64() -> bool:
    return platform.machine().lower() in ("x86_64", "amd64")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(65536):
            h.update(chunk)
    return h.hexdigest()


def format_mtime(ts: float) -> str:
    return datetime.datetime.fromtimestamp(ts, tz=datetime.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")


def newest_source_mtime(repo: Path = REPO) -> tuple[float, Path | None]:
    """Return (mtime, path) of the newest Rust/C/Trout source file under crates/ or std/."""
    newest_ts = 0.0
    newest_path: Path | None = None
    for sub in ("crates", "std"):
        base = repo / sub
        if not base.is_dir():
            continue
        for dirpath, dirnames, filenames in os.walk(base):
            dirnames[:] = [d for d in dirnames if d not in ("target", ".git", "node_modules")]
            for name in filenames:
                if not name.endswith((".rs", ".c", ".h", ".tr", ".toml")):
                    continue
                p = Path(dirpath) / name
                try:
                    ts = p.stat().st_mtime
                except OSError:
                    continue
                if ts > newest_ts:
                    newest_ts = ts
                    newest_path = p
    return newest_ts, newest_path


def check_artifact_staleness(artifact: Path, repo: Path = REPO) -> tuple[bool, Path | None]:
    """Return (is_stale, newest_source) comparing artifact mtime against crates/ and std/."""
    try:
        art_mtime = artifact.stat().st_mtime
    except OSError:
        return False, None
    src_mtime, src_path = newest_source_mtime(repo)
    if src_path is not None and art_mtime < src_mtime:
        return True, src_path
    return False, src_path


def _pick_newest(candidates: list[Path]) -> Path | None:
    existing = [p for p in candidates if p.is_file()]
    if not existing:
        return None
    return max(existing, key=lambda p: p.stat().st_mtime)


def executable(name: str) -> str:
    return name + ".exe" if sys.platform == "win32" else name


def archive_name() -> str:
    return "trout_rt.lib" if sys.platform == "win32" else "libtrout_rt.a"


def clang_driver() -> str:
    if sys.platform == "win32":
        return windows_host.clang()
    return os.environ.get("TROUT_CC") or shutil.which("clang") or "clang"


def native_flags(archive: str | Path | None) -> list[str]:
    if sys.platform != "win32":
        return []
    flags = ["--linker", windows_host.linker()]
    if archive:
        flags.extend(["--runtime-archive", str(archive)])
    return flags


def discover_trout(repo: Path = REPO) -> Path | None:
    if env := os.environ.get("TROUT_BIN"):
        p = Path(env)
        return p.resolve() if p.is_file() else None
    picked = _pick_newest([repo / "target" / profile / executable("trout") for profile in ("release", "debug")])
    if picked is not None:
        return picked
    found = shutil.which(executable("trout"))
    return Path(found) if found else None


def discover_trout_rt_archive(repo: Path = REPO) -> Path | None:
    env = os.environ.get("TROUT_RT_ARCHIVE")
    if not env and sys.platform == "win32":
        env = os.getenv("TROUT_RUNTIME_ARCHIVE_X86_64_PC_WINDOWS_MSVC") or os.getenv("TROUT_RUNTIME_ARCHIVE")
    if env:
        p = Path(env)
        if not p.is_file():
            raise SystemExit(f"error: TROUT_RT_ARCHIVE does not exist: {p}")
        return p.resolve()
    return _pick_newest([
        repo / "target" / profile / archive_name() for profile in ("runtime", "release", "debug")
    ])


def discover_blood() -> Path | None:
    if env := os.environ.get("BLOOD_BIN"):
        p = Path(env)
        return p if p.is_file() else None
    if found := shutil.which("blood"):
        return Path(found)
    for cand in (
        Path.home() / ".blood/bin/blood",
        Path.home() / ".local/blood/blood",
        Path.home() / ".blood-install/blood",
    ):
        if cand.is_file():
            return cand
    return None


def discover_rustc() -> Path | None:
    if env := os.environ.get("RUSTC_BIN"):
        p = Path(env)
        return p if p.is_file() else None
    found = shutil.which("rustc")
    return Path(found) if found else None


_LAUNCHER: Path | None = None
_LAUNCHER_TRIED = False


def ensure_launcher() -> Path | None:
    """Compile the native launcher once. Only Unix has a wait4 fallback."""
    global _LAUNCHER, _LAUNCHER_TRIED
    if _LAUNCHER_TRIED:
        return _LAUNCHER
    if sys.platform == "win32":
        OUT.mkdir(parents=True, exist_ok=True)
        src = ROOT / "measure_windows.c"
        exe = OUT / "measure_windows.exe"
        subprocess.run([clang_driver(), *windows_host.LAUNCHER_FLAGS, "-o", str(exe), str(src), "-lpsapi"],
                       check=True)
        _LAUNCHER = exe
        _LAUNCHER_TRIED = True
        return exe
    _LAUNCHER_TRIED = True
    src = ROOT / "measure_rss.c"
    exe = OUT / f"measure_rss-{sys.platform}-{platform.machine()}"
    if exe.exists() and exe.stat().st_mtime >= src.stat().st_mtime:
        _LAUNCHER = exe
        return exe
    cc = next((c for c in (shutil.which(n) for n in ("cc", "clang", "gcc")) if c), None)
    if cc is None:
        print("warning: no C compiler found; falling back to Python wait4 for RSS (inflated on Linux)", file=sys.stderr)
        return None
    flags = ["-O2"] if sys.platform == "darwin" else ["-O2", "-std=c99", "-D_GNU_SOURCE"]
    OUT.mkdir(parents=True, exist_ok=True)
    proc = subprocess.run([cc, *flags, "-o", str(exe), str(src)], capture_output=True, text=True)
    if proc.returncode != 0:
        print(f"warning: failed to compile measure_rss.c; falling back to Python wait4 for RSS: {proc.stderr.strip()}", file=sys.stderr)
        return None
    _LAUNCHER = exe
    return exe


def rss_source() -> str:
    if ensure_launcher() is None:
        return "python-wait4"
    return "win32-peak-working-set" if sys.platform == "win32" else "launcher"


def launcher_command(launcher: Path, stats: Path, cmd: list[str], timeout_s: float = 300) -> list[str]:
    prefix = [str(launcher), "--rusage", str(stats)]
    if sys.platform == "win32":
        return [*prefix, str(int(timeout_s * 1000)), subprocess.list2cmdline(cmd)]
    return [*prefix, *cmd]


def read_usage(path: Path) -> tuple[int, float, int, float, float]:
    if not path.is_file():
        raise RuntimeError("missing child counters")
    rc, ns, kib, user_us, sys_us = map(int, path.read_text().split())
    return rc, ns / 1e9, kib, user_us / 1000, sys_us / 1000


def run_timed_child_rusage(
    cmd: list[str],
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout_s: float = 300,
) -> tuple[int, str, float, int, float, float]:
    """Run a child process and return (returncode, stdout, elapsed_s, maxrss_kib, user_ms, sys_ms)."""
    launcher = ensure_launcher()
    if launcher is not None:
        with tempfile.TemporaryDirectory() as tmp:
            stats_path = Path(tmp) / "stats"
            proc = subprocess.run(
                launcher_command(launcher, stats_path, cmd, timeout_s),
                cwd=str(cwd) if cwd else None,
                env=env,
                capture_output=True,
                text=True,
            )
            if proc.returncode != 0:
                raise RuntimeError(f"Command failed ({proc.returncode}): {' '.join(cmd)}\nstderr: {proc.stderr}")
            rc, wall, rss, user, system = read_usage(stats_path)
            if rc != proc.returncode:
                raise RuntimeError(f"inconsistent child exit status: {rc} != {proc.returncode}")
        return rc, proc.stdout.strip(), wall, rss, user, system
    t0 = time.perf_counter()
    # wait4 must reap the process itself. Spool both streams so neither
    # pipe can block the child while we wait.
    with tempfile.TemporaryFile(mode="w+") as out, tempfile.TemporaryFile(mode="w+") as err:
        proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=out, stderr=err)
        _, status, rusage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        out.seek(0)
        err.seek(0)
        out_text, err_text = out.read(), err.read()
    elapsed = time.perf_counter() - t0
    rc = os.waitstatus_to_exitcode(status)
    if rc != 0:
        raise RuntimeError(f"Command failed ({rc}): {' '.join(cmd)}\nstderr: {err_text}")
    # Linux reports ru_maxrss in KiB; macOS reports bytes.
    maxrss_kib = int(rusage.ru_maxrss // 1024) if sys.platform == "darwin" else int(rusage.ru_maxrss)
    return rc, out_text.strip(), elapsed, maxrss_kib, rusage.ru_utime * 1000.0, rusage.ru_stime * 1000.0


def run_timed_child(
    cmd: list[str],
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
) -> tuple[int, str, float, int]:
    """Run a child process and return (returncode, stdout, elapsed_s, maxrss_kib)."""
    rc, out, elapsed, maxrss, _, _ = run_timed_child_rusage(cmd, cwd=cwd, env=env)
    return rc, out, elapsed, maxrss


def build_cmd(
    cmd: list[str],
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
) -> float:
    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    elapsed = time.perf_counter() - t0
    if res.returncode != 0:
        raise RuntimeError(
            f"Build failed ({res.returncode}): {' '.join(cmd)}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return elapsed


def file_size(path: Path) -> int:
    return path.stat().st_size


def stripped_size(path: Path, scratch: Path) -> int:
    if sys.platform == "win32":
        # lld-link normally emits no COFF symbol table in executable images.
        with path.open("rb") as image:
            if image.read(2) != b"MZ":
                raise ValueError(f"expected PE: {path}")
            image.seek(0x3c)
            image.seek(int.from_bytes(image.read(4), "little"))
            header = image.read(24)
            if len(header) != 24 or header[:6] != b"PE\0\0\x64\x86":
                raise ValueError(f"expected x64 PE: {path}")
            if not int.from_bytes(header[16:20], "little"):
                return file_size(path)
        strip_bin = windows_host.tool("llvm-strip.exe", None)
    else:
        strip_bin = shutil.which("strip")
    if not strip_bin:
        return file_size(path)
    copy_path = scratch / (path.name + ".stripped")
    shutil.copy2(path, copy_path)
    flag = "-x" if sys.platform == "darwin" else "--strip-all"
    subprocess.run([strip_bin, flag, str(copy_path)], check=True)
    return copy_path.stat().st_size


def build_trout_v3(
    trout_bin: Path,
    rt_archive: Path,
    clang_bin: str,
    tr_file: Path,
    out_bin: Path,
    scratch: Path,
) -> float:
    """ISA-normalized probe: compile Trout's emitted LLVM IR with clang -O3 -march=x86-64-v3."""
    t0 = time.perf_counter()
    ll_path = scratch / (tr_file.stem + ".ll")
    obj_path = scratch / (tr_file.stem + ".o")
    entry_o = scratch / "entry_i64.o"
    if not entry_o.exists():
        entry_flags = ["-O3", "-UTROUT_UNIT_MAIN", "-c"]
        if sys.platform != "darwin":
            entry_flags = ["-O3", "-fPIC", "-ffunction-sections", "-fdata-sections", "-UTROUT_UNIT_MAIN", "-c"]
        build_cmd([clang_bin, *entry_flags, str(REPO / "crates/trout-rt-abi/entry.c"), "-o", str(entry_o)])
    res = subprocess.run(
        [str(trout_bin), "build", "--release", "--emit-ir", str(tr_file)],
        cwd=str(REPO),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    ll_path.write_text(res.stdout)
    compile_flags = ["-O3", "-march=x86-64-v3"]
    if sys.platform != "darwin":
        compile_flags += ["-fPIC", "-ffunction-sections", "-fdata-sections"]
    build_cmd([clang_bin, *compile_flags, "-x", "ir", "-c", str(ll_path), "-o", str(obj_path)])
    if sys.platform == "darwin":
        link_flags = ["-Wl,-dead_strip"]
        link_libs = ["-liconv", "-lSystem", "-lc", "-lm"]
    else:
        link_flags = ["-Wl,--gc-sections"]
        link_libs = ["-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-ldl", "-lc"]
    build_cmd([
        clang_bin, "-O3", *link_flags,
        str(entry_o), str(obj_path), str(rt_archive), *link_libs,
        "-o", str(out_bin),
    ])
    return time.perf_counter() - t0


def elf_sections(path: Path) -> dict[str, int] | None:
    if sys.platform == "win32":
        return None
    readelf = shutil.which("readelf")
    if not readelf:
        return None
    res = subprocess.run(
        [readelf, "-S", "-W", str(path)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if res.returncode != 0:
        return None
    sections: dict[str, int] = {}
    for line in res.stdout.splitlines():
        line = line.strip()
        if not line.startswith("["):
            continue
        close = line.find("]")
        if close < 0:
            continue
        parts = line[close + 1:].split()
        if len(parts) < 5:
            continue
        name = parts[0]
        try:
            size = int(parts[4], 16)
        except ValueError:
            continue
        if size > 0:
            sections[name] = size
    return sections


def compare_reports(base_path: Path, cand_path: Path) -> None:
    base = json.loads(base_path.read_text())
    cand = json.loads(cand_path.read_text())
    bm, cm = base["meta"], cand["meta"]
    if bm.get("platform") != cm.get("platform"):
        raise ValueError("incompatible platform")
    if bm.get("platform", "").startswith("Windows"):
        errors = windows_host.compatibility(bm, cm)
        if bm.get("rss_source") != cm.get("rss_source"):
            errors.append("measurement source mismatch")
        if any(m.get("trout_bin_stale") or m.get("trout_rt_stale") for m in (bm, cm)):
            errors.append("stale toolchain")
        if errors:
            raise ValueError(", ".join(errors))
    for bench in base["benchmarks"].keys() & cand["benchmarks"].keys():
        if base["benchmarks"][bench].get("checksum") != cand["benchmarks"][bench].get("checksum"):
            raise ValueError(f"{bench} checksum mismatch")
    print(f"Baseline:  {base_path} ({base['meta'].get('trout_version', 'unknown')})")
    print(f"Candidate: {cand_path} ({cand['meta'].get('trout_version', 'unknown')})\n")
    base_rss = base["meta"].get("rss_source", "python-wait4")
    cand_rss = cand["meta"].get("rss_source", "python-wait4")
    if base_rss != cand_rss:
        print(
            f"warning: RSS measured differently (base: {base_rss}, candidate: {cand_rss}); "
            "maxrss and, to a lesser degree, wall time are not comparable",
            file=sys.stderr,
        )
    base_bin = base["meta"].get("trout_bin")
    cand_bin = cand["meta"].get("trout_bin")
    if base_bin and cand_bin and base_bin != cand_bin:
        print(
            f"warning: reports used different trout binaries (base: {base_bin}, candidate: {cand_bin})",
            file=sys.stderr,
        )
    print(f"{'benchmark':14s} {'variant':18s} {'base ms':>10s} {'cand ms':>10s} {'speedup':>9s} {'base strip':>11s} {'cand strip':>11s}")
    print("-" * 92)
    for bench, binfo in base["benchmarks"].items():
        if bench not in cand["benchmarks"]:
            continue
        cinfo = cand["benchmarks"][bench]
        variants = sorted(set(binfo.get("builds", {})) & set(cinfo.get("builds", {})))
        for v in variants:
            if not v.startswith("trout"):
                continue
            b_strip = binfo["builds"][v]["stripped_bytes"]
            c_strip = cinfo["builds"][v]["stripped_bytes"]
            b_run = binfo.get("runs", {}).get(v)
            c_run = cinfo.get("runs", {}).get(v)
            if b_run and c_run:
                bm, cm = b_run["median_ms"], c_run["median_ms"]
                ratio = f"{bm / cm:.2f}x" if cm > 0 else "n/a"
                print(f"{bench:14s} {v:18s} {bm:10.2f} {cm:10.2f} {ratio:>9s} {b_strip:11,d} {c_strip:11,d}")
            else:
                print(f"{bench:14s} {v:18s} {'-':>10s} {'-':>10s} {'-':>9s} {b_strip:11,d} {c_strip:11,d}")


def main() -> None:
    parser = argparse.ArgumentParser(description="Run Trout vs Rust vs Blood benchmarks.")
    parser.add_argument("--runs", type=int, default=7, help="Timed runs per benchmark (default: 7)")
    parser.add_argument("--warmup", type=int, default=2, help="Warmup runs per benchmark (default: 2)")
    parser.add_argument("--only", type=str, default="", help="Comma-separated subset of benchmarks")
    parser.add_argument("--langs", type=str, default="trout,rust,blood", help="Comma-separated languages: trout,rust,blood")
    parser.add_argument("--skip-build", action="store_true", help="Reuse already built binaries")
    parser.add_argument("--out", type=Path, default=OUT / "results.json", help="Output JSON path")
    parser.add_argument("--compare", nargs=2, metavar=("BASE_JSON", "CAND_JSON"), help="Compare two saved result JSON files")
    args = parser.parse_args()

    if args.compare:
        compare_reports(Path(args.compare[0]), Path(args.compare[1]))
        return

    requested_langs = {s.strip().lower() for s in args.langs.split(",") if s.strip()}
    selected = [s.strip() for s in args.only.split(",") if s.strip()] if args.only else ALL_BENCHMARKS

    trout_bin = discover_trout() if "trout" in requested_langs else None
    trout_rt = discover_trout_rt_archive()
    rustc_bin = discover_rustc() if "rust" in requested_langs else None
    blood_bin = discover_blood() if "blood" in requested_langs else None
    clang_bin = clang_driver()
    flags = native_flags(trout_rt) if trout_bin else []

    if "trout" in requested_langs and trout_bin is None:
        sys.exit("error: trout binary not found; build with `cargo build --release -p trout-cli && cargo build --profile runtime -p trout-rt-abi` or set TROUT_BIN")
    if "rust" in requested_langs and rustc_bin is None:
        print("warning: rustc not found on PATH; skipping Rust benchmarks", file=sys.stderr)
    if "blood" in requested_langs and blood_bin is None:
        print("warning: blood not found (install from https://github.com/anomalyco/blood or set BLOOD_BIN); skipping Blood benchmarks", file=sys.stderr)

    x64 = is_x86_64() and sys.platform != "win32"
    scratch = OUT / "scratch"
    scratch.mkdir(parents=True, exist_ok=True)

    meta: dict[str, object] = {
        "platform": f"{platform.system()} {platform.machine()}",
        "clang_version": subprocess.check_output([clang_bin, "--version"], text=True).splitlines()[0],
        "runs": args.runs,
        "warmup": args.warmup,
        "rss_source": rss_source(),
    }
    if sys.platform == "win32":
        meta["windows"] = windows_host.provenance(sha256_file)
        skipped = {"x86-64-v3": "Unix IR relink requires ELF/Mach-O startup and link flags"}
        for lang, binary in (("rust", rustc_bin), ("blood", blood_bin)):
            if lang in requested_langs and not binary:
                skipped[lang] = "optional compiler unavailable"
        meta["skipped"] = skipped
    if trout_bin:
        print(f"trout: {trout_bin} (built {format_mtime(trout_bin.stat().st_mtime)})", flush=True)
        stale, newest_src = check_artifact_staleness(trout_bin)
        if stale and newest_src is not None:
            print(
                f"warning: {trout_bin} is older than {newest_src}; rebuild or set TROUT_BIN",
                file=sys.stderr,
            )
        meta["trout_version"] = subprocess.check_output([str(trout_bin), "--version"], text=True).strip()
        meta["trout_bin"] = str(trout_bin)
        meta["trout_bin_sha256"] = sha256_file(trout_bin)
        meta["trout_bin_stale"] = stale
    if trout_rt:
        print(f"trout_rt: {trout_rt} (built {format_mtime(trout_rt.stat().st_mtime)})", flush=True)
        rt_stale, newest_src = check_artifact_staleness(trout_rt)
        if rt_stale and newest_src is not None:
            print(
                f"warning: {trout_rt} is older than {newest_src}; rebuild or set TROUT_RT_ARCHIVE",
                file=sys.stderr,
            )
        meta["trout_rt_archive"] = str(trout_rt)
        meta["trout_rt_sha256"] = sha256_file(trout_rt)
        meta["trout_rt_stale"] = rt_stale
    if rustc_bin:
        meta["rustc_version"] = subprocess.check_output([str(rustc_bin), "--version"], text=True).strip()
    if blood_bin:
        meta["blood_version"] = subprocess.check_output([str(blood_bin), "--version"], text=True).strip()

    results: dict[str, dict] = {"meta": meta, "benchmarks": {}}

    base_env = os.environ.copy()
    generic_env = os.environ.copy()
    generic_env["BLOOD_CPU"] = "generic"

    for bench in selected:
        print(f"\n=== Benchmark: {bench} ===", flush=True)
        entry: dict[str, object] = {"builds": {}, "runs": {}}
        binary = executable(bench)
        tr_src = ROOT / "trout" / f"{bench}.tr"
        rs_src = ROOT / "rust" / f"{bench}.rs"
        bl_entry = f"bench.{bench}.main"

        build_plan: list[tuple[str, Path, Callable[[], float]]] = []

        if trout_bin:
            build_plan.extend([
                (
                    "trout_cranelift",
                    OUT / "trout_cranelift" / binary,
                    lambda p=OUT / "trout_cranelift" / binary: build_cmd(
                        [str(trout_bin), "build", "--bin", *flags, "--backend", "cranelift", "-o", str(p), str(tr_src)],
                        cwd=REPO,
                    ),
                ),
                (
                    "trout_llvm",
                    OUT / "trout_llvm" / binary,
                    lambda p=OUT / "trout_llvm" / binary: build_cmd(
                        [str(trout_bin), "build", "--bin", *flags, "--release", "-o", str(p), str(tr_src)],
                        cwd=REPO,
                    ),
                ),
                (
                    "trout_llvm_thinlto",
                    OUT / "trout_llvm_thinlto" / binary,
                    lambda p=OUT / "trout_llvm_thinlto" / binary: build_cmd(
                        [str(trout_bin), "build", "--bin", *flags, "--release", "--lto=thin", "-o", str(p), str(tr_src)],
                        cwd=REPO,
                    ),
                ),
            ])
            if x64 and trout_rt is not None:
                build_plan.append((
                    "trout_llvm_v3",
                    OUT / "trout_llvm_v3" / binary,
                    lambda p=OUT / "trout_llvm_v3" / binary: build_trout_v3(
                        trout_bin, trout_rt, clang_bin, tr_src, p, scratch
                    ),
                ))
            if bench == "sha256_4mb":
                rt_tr = ROOT / "trout" / "sha256_rt_4mb.tr"
                build_plan.append((
                    "trout_rt_crypto",
                    OUT / "trout_rt_crypto" / binary,
                    lambda p=OUT / "trout_rt_crypto" / binary: build_cmd(
                        [str(trout_bin), "build", "--bin", *flags, "--release", "-o", str(p), str(rt_tr)],
                        cwd=REPO,
                    ),
                ))

        if rustc_bin:
            build_plan.append((
                "rust_o3",
                OUT / "rust_o3" / binary,
                lambda p=OUT / "rust_o3" / binary: build_cmd(
                    [str(rustc_bin), "-C", "opt-level=3", str(rs_src), "-o", str(p)],
                    cwd=REPO,
                ),
            ))
            if x64:
                build_plan.append((
                    "rust_o3_v3",
                    OUT / "rust_o3_v3" / binary,
                    lambda p=OUT / "rust_o3_v3" / binary: build_cmd(
                        [str(rustc_bin), "-C", "opt-level=3", "-C", "target-cpu=x86-64-v3", str(rs_src), "-o", str(p)],
                        cwd=REPO,
                    ),
                ))
            build_plan.extend([
                (
                    "rust_o3_lean",
                    OUT / "rust_o3_lean" / binary,
                    lambda p=OUT / "rust_o3_lean" / binary: build_cmd(
                        [
                            str(rustc_bin), "-C", "opt-level=3", "-C", "lto=fat",
                            "-C", "panic=abort", "-C", "codegen-units=1", "-C", "strip=symbols",
                            str(rs_src), "-o", str(p),
                        ],
                        cwd=REPO,
                    ),
                ),
                (
                    "rust_optz",
                    OUT / "rust_optz" / binary,
                    lambda p=OUT / "rust_optz" / binary: build_cmd(
                        [
                            str(rustc_bin), "-C", "opt-level=z", "-C", "lto=fat",
                            "-C", "panic=abort", "-C", "codegen-units=1", "-C", "strip=symbols",
                            str(rs_src), "-o", str(p),
                        ],
                        cwd=REPO,
                    ),
                ),
            ])

        if blood_bin:
            build_plan.extend([
                (
                    "blood_rel",
                    OUT / "blood_rel" / binary,
                    lambda p=OUT / "blood_rel" / binary: build_cmd(
                        [str(blood_bin), "build", bl_entry, "-o", str(p)],
                        cwd=ROOT / "blood",
                        env=base_env,
                    ),
                ),
                (
                    "blood_generic",
                    OUT / "blood_generic" / binary,
                    lambda p=OUT / "blood_generic" / binary: build_cmd(
                        [str(blood_bin), "build", bl_entry, "-o", str(p)],
                        cwd=ROOT / "blood",
                        env=generic_env,
                    ),
                ),
                (
                    "blood_optz",
                    OUT / "blood_optz" / binary,
                    lambda p=OUT / "blood_optz" / binary: build_cmd(
                        [str(blood_bin), "build", "--opt", "z", bl_entry, "-o", str(p)],
                        cwd=ROOT / "blood",
                        env=base_env,
                    ),
                ),
            ])

        for vname, bin_path, fn in build_plan:
            bin_path.parent.mkdir(parents=True, exist_ok=True)
            compile_s = 0.0
            if not (args.skip_build and bin_path.exists()):
                compile_s = fn()
            raw_bytes = file_size(bin_path)
            strip_bytes = stripped_size(bin_path, scratch)
            b_rec: dict[str, object] = {
                "compile_ms": round(compile_s * 1000.0, 2),
                "raw_bytes": raw_bytes,
                "stripped_bytes": strip_bytes,
            }
            if vname in ("trout_llvm", "rust_o3", "rust_o3_lean", "blood_rel", "trout_rt_crypto"):
                if secs := elf_sections(bin_path):
                    b_rec["sections"] = secs
            entry["builds"][vname] = b_rec

        # Hard parity gate across all variants
        expected_out: str | None = None
        for vname, bin_path, _ in build_plan:
            _, out_text, _, _ = run_timed_child([str(bin_path)])
            if expected_out is None:
                expected_out = out_text
            elif out_text != expected_out:
                raise RuntimeError(
                    f"PARITY MISMATCH on {bench} ({vname}): expected {expected_out!r}, got {out_text!r}"
                )
        entry["checksum"] = expected_out
        print(f"  parity OK: {expected_out!r}", flush=True)

        if bench in SIZE_ONLY_BENCHMARKS:
            results["benchmarks"][bench] = entry
            continue

        timed_variants = [
            (vname, bin_path)
            for vname, bin_path, _ in build_plan
            if vname in (
                "trout_cranelift",
                "trout_llvm",
                "trout_llvm_thinlto",
                "trout_llvm_v3",
                "trout_rt_crypto",
                "rust_o3",
                "rust_o3_v3",
                "blood_rel",
                "blood_generic",
            )
        ]

        for _, bin_path in timed_variants:
            for _ in range(args.warmup):
                run_timed_child([str(bin_path)])

        samples: dict[str, list[float]] = {v: [] for v, _ in timed_variants}
        rss_samples: dict[str, list[int]] = {v: [] for v, _ in timed_variants}
        cpu_user = {v: [] for v, _ in timed_variants}
        cpu_system = {v: [] for v, _ in timed_variants}
        for run_idx in range(args.runs):
            order = timed_variants if (run_idx % 2 == 0) else list(reversed(timed_variants))
            for vname, bin_path in order:
                _, out_text, elapsed, maxrss, user, system = run_timed_child_rusage([str(bin_path)])
                cpu_user[vname].append(user)
                cpu_system[vname].append(system)
                assert out_text == expected_out
                samples[vname].append(elapsed * 1000.0)
                rss_samples[vname].append(maxrss)

        for vname, _ in timed_variants:
            s = sorted(samples[vname])
            med = statistics.median(s)
            p95 = s[min(len(s) - 1, int(round(0.95 * (len(s) - 1))))]
            entry["runs"][vname] = {
                "min_ms": round(s[0], 3),
                "median_ms": round(med, 3),
                "p95_ms": round(p95, 3),
                "mean_ms": round(statistics.mean(s), 3),
                "stdev_ms": round(statistics.stdev(s), 3) if len(s) > 1 else 0.0,
                "maxrss_kib": max(rss_samples[vname]),
                "samples_ms": [round(x, 3) for x in samples[vname]],
                "samples_maxrss_kib": rss_samples[vname],
                "samples_cpu_user_ms": cpu_user[vname],
                "samples_cpu_sys_ms": cpu_system[vname],
            }
            print(
                f"  {vname:20s}  median={med:8.2f} ms  min={s[0]:8.2f} ms  "
                f"rss={max(rss_samples[vname]):6d} KiB  raw={entry['builds'][vname]['raw_bytes']:9d} B  "
                f"strip={entry['builds'][vname]['stripped_bytes']:9d} B",
                flush=True,
            )

        results["benchmarks"][bench] = entry

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(results, indent=2))
    print(f"\nWrote {args.out}")


if __name__ == "__main__":
    main()
