"""Run from the repository root in an x64 Visual Studio developer shell."""
import hashlib
import json
import os
import platform
from pathlib import Path
import statistics
import subprocess
import sys

SOURCE = Path("crates/trout-rt-abi/probes").resolve()
OUT = Path("target/windows-abi").resolve()


def run(*args, **kwargs):
    print("+", *args, flush=True)
    return subprocess.run(args, check=True, timeout=180, **kwargs)


def build():
    run("rustc", "-Vv")
    print(platform.platform(), platform.processor(), sys.version)
    print("MSVC", os.getenv("VCToolsVersion"), "SDK", os.getenv("WindowsSDKVersion"))
    rust = ["rustc", "--edition=2024", "-Dwarnings", SOURCE / "windows.rs"]
    run(*rust, "--test", "-o", "tests.exe")
    run(OUT / "tests.exe", "--test-threads=1")
    run(*rust, "--crate-type=staticlib", "-Cpanic=abort", "-Copt-level=3",
        "-Ccodegen-units=256", "--print", "native-static-libs=libs.txt", "-o", "abi.lib")
    print("ABI SHA-256", hashlib.sha256(Path("abi.lib").read_bytes()).hexdigest())
    libs = Path("libs.txt").read_text().split()
    for name in ["windows", "noop", "hello"]:
        source = SOURCE / ("windows.c" if name == "windows" else "minimal.c")
        defines = ["/DHELLO"] if name == "hello" else []
        run("cl.exe", "/O2", "/MD", "/utf-8", *defines, source, f"/Fe{name}.exe",
            "/link", "/OPT:REF", f"/MAP:{name}.map", "abi.lib", "psapi.lib", *libs)


def probe(mode, status=0, stdout=subprocess.PIPE, stderr=subprocess.PIPE):
    result = subprocess.run([OUT / "windows.exe", str(mode)], timeout=60,
                            stdout=stdout, stderr=stderr)
    assert result.returncode & 0xffffffff == status, (mode, result.returncode, result.stderr)
    return result


def check():
    probe("map")
    for side in ["low", "high"]:
        probe(side, 0xc0000005)  # STATUS_ACCESS_VIOLATION
    probe("console")
    expected = "Trout 水 🐟\n".encode() + b"\0\xff\r\n\0\n-9223372036854775808\n"
    text = probe("text", 37)
    assert text.stdout == expected and text.stderr == b""
    with open("redirect.bin", "wb") as file:
        probe("text", 37, stdout=file)
    assert Path("redirect.bin").read_bytes() == expected
    for code, reason in [(100, "assertion failed"), (104, "stack pool exhausted (Box or async `dyn` call)"),
                         (106, "runtime trap"), (357, "runtime trap")]:
        result = probe(code, code & 255)
        assert result.stdout == b""
        assert result.stderr == f"trout trap ({code}): {reason}\n".encode()
    reader, writer = os.pipe()
    os.close(reader)
    with os.fdopen(writer, "wb") as broken:
        assert probe("text", 1, stdout=broken).stderr == b""
        probe(104, 104, stderr=broken)
    sizes = {}
    for name, expected in [("noop", b""), ("hello", b"hello\n")]:
        exe = OUT / (name + ".exe")
        assert run(exe, capture_output=True).stdout == expected
        symbols = Path(name + ".map").read_bytes().lower()
        imports = run("dumpbin", "/imports", exe, capture_output=True).stdout.lower()
        assert (b"trout_rt_print_str" in symbols) == (name == "hello")
        assert not any(x in symbols + imports for x in
                       [b"trout_rt_net_", b"trout_rt_tls_", b"rustls", b"ws2_32.dll"])
        sizes[name] = exe.stat().st_size
    return sizes


def benchmark():
    fields = ("reserve_us", "first_touch_us", "release_us", "churn_100_pairs_us",
              "reserved_bytes", "committed_bytes", "private_bytes", "peak_commit_bytes")
    rows = [list(map(float, line.split())) for line in probe("measure").stdout.splitlines()]
    pipe = probe("pipe")
    assert pipe.stdout == (b"x" * (1024 * 1024) + b"\n") * 32
    raw = dict(zip(fields, zip(*rows, strict=True), strict=True))
    raw["pipe_MiB_s"] = [1 / float(s) for s in pipe.stderr.splitlines()]
    summary = {}
    for field, values in raw.items():
        assert len(values) == 32
        samples = sorted(values[2:])
        summary[field] = dict(median=statistics.median(samples), p95=samples[28], peak=samples[-1])
    return dict(summary=summary, warmups=2, raw=raw)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    os.chdir(OUT)
    build()
    sizes = check()
    report = benchmark()
    print("Executable sizes (bytes)", sizes)
    print(json.dumps(report["summary"], indent=2))
    Path("results.json").write_text(json.dumps(dict(report, binary_bytes=sizes), indent=2))
