"""MSVC benchmark provenance shared by the CLI, workload and concurrency harnesses."""
from __future__ import annotations

import os
import platform
import re
import shutil
import subprocess
from pathlib import Path

TARGET = "x86_64-pc-windows-msvc"
LAUNCHER_FLAGS = [f"--target={TARGET}", "-O2", "-fuse-ld=lld"]
METRICS = {
    "maxrss_kib": "child GetProcessMemoryInfo.PeakWorkingSetSize / 1024 (KiB), not private commit",
    "cpu_user_ms": "child GetProcessTimes user time (ms)",
    "cpu_sys_ms": "child GetProcessTimes kernel time (ms)",
    "wall_ms": "QueryPerformanceCounter from CreateProcessW to child exit (ms), including startup",
    "server_wall_ms": "loopback client batch duration (perf_counter, ms), excludes server startup",
    "raw_bytes": "PE file length (bytes)",
    "stripped_bytes": "PE bytes without COFF symbols, external PDB excluded",
    "unsupported": ["private commit", "peak OS handle count", "descendant CPU and memory"],
}


def tool(name: str, override: str | None) -> str:
    path = shutil.which(override or name)
    if not path and not override:
        path = str(Path(os.environ["ProgramFiles"]) / "LLVM/bin" / name)
    if not path or not Path(path).is_file():
        raise SystemExit(f"error: install LLVM for MSVC or correct the path to {override or name}")
    return str(Path(path).absolute())


def clang() -> str:
    return tool("clang.exe", os.environ.get("TROUT_CC"))


def linker() -> str:
    return tool("lld-link.exe", os.environ.get("TROUT_LINKER_X86_64_PC_WINDOWS_MSVC")
                or os.environ.get("TROUT_LINKER"))


def power_mode() -> str | None:
    # The active power plan and its effective overlay are independent.
    import ctypes
    import uuid

    try:
        guid = ctypes.create_string_buffer(16)
        if ctypes.windll.powrprof.PowerGetEffectiveOverlayScheme(guid) == 0:
            return str(uuid.UUID(bytes_le=guid.raw))
    except (AttributeError, OSError):
        pass
    return None


def provenance(digest) -> dict:
    import winreg

    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
        cpu = winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    try:
        output = subprocess.check_output(["powercfg.exe", "/getactivescheme"])
        match = re.search(rb"[\da-fA-F]{8}-(?:[\da-fA-F]{4}-){3}[\da-fA-F]{12}", output)
    except (OSError, subprocess.CalledProcessError):
        match = None
    tools = {}
    for name, path in (("clang", clang()), ("lld-link", linker())):
        tools[name] = {
            "path": path,
            "sha256": digest(Path(path)),
            "version": subprocess.check_output([path, "--version"], text=True).splitlines()[0],
        }
    return {
        "target": TARGET,
        "windows_build": platform.version(),
        "sdk": os.getenv("WindowsSDKVersion"),
        "vc_tools": os.getenv("VCToolsVersion"),
        "cpu": cpu,
        "logical_cpus": os.cpu_count(),
        "power_mode": power_mode(),
        "power_scheme": match.group().decode("ascii") if match else None,
        "tools": tools,
        "rustc": subprocess.check_output(["rustc", "-vV"], text=True).strip() if shutil.which("rustc") else None,
        "launcher_sha256": digest(Path(__file__).with_name("measure_windows.c")),
        "launcher_flags": LAUNCHER_FLAGS,
        "flags": {key: os.environ.get(key) for key in (
            "RUSTFLAGS", "CFLAGS", "TROUT_SYSROOT", "TROUT_SYSROOT_X86_64_PC_WINDOWS_MSVC",
            "TROUT_CPU", "TROUT_WORKERS", "TROUT_WINDOWS_SDK", "TROUT_TELEMETRY_OUT",
        )},
        "metrics": METRICS,
    }


def compatibility(base: dict, candidate: dict) -> list[str]:
    a, b = base.get("windows"), candidate.get("windows")
    required = ("sdk", "vc_tools", "power_scheme", "cpu", "windows_build", "tools", "metrics")
    if not a or not b:
        return ["missing Windows host, SDK, power scheme or measurement provenance"]
    missing = sorted({k for report in (a, b) for k in required if not report.get(k)})
    if missing:
        hint = " (run from an x64 Developer PowerShell so WindowsSDKVersion and VCToolsVersion are set)" if {"sdk", "vc_tools"} & set(missing) else ""
        return [f"missing Windows provenance: {', '.join(missing)}{hint}"]
    errors = [f"Windows {k} mismatch" for k in sorted(a.keys() | b.keys()) if a.get(k) != b.get(k)]
    for report in (base, candidate):
        if not (report.get("trout_bin_sha256") or report.get("trout_sha256")):
            errors.append("missing Windows compiler identity")
        if report.get("trout_rt_archive") and not report.get("trout_rt_sha256"):
            errors.append("missing Windows runtime identity")
        if report.get("rss_source") != "win32-peak-working-set":
            errors.append("missing Windows child counters")
    if bool(base.get("trout_rt_archive")) != bool(candidate.get("trout_rt_archive")):
        errors.append("Windows runtime selection mismatch")
    return errors
