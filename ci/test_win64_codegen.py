"""From the repo root after cargo build -p trout-cli. Cross hosts inspect objects only."""
import json
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess
import tempfile

TARGET = "x86_64-pc-windows-msvc"
OUT = Path("target/win64")
SRC = Path("ci/win64")
CLI = Path("target/debug/trout.exe" if os.name == "nt" else "target/debug/trout")
# Frame overhead depends on the register allocator. Measure it from the prologue.
SIZES = [512, *range(3776, 4049, 16), *range(65232, 65489, 16), 65536, 262144]


def run(*cmd, status=0, stderr=""):
    print("+", *cmd, flush=True)
    proc = subprocess.run(cmd, capture_output=True, timeout=180, text=True)
    assert proc.returncode == status, (proc.returncode, proc.stdout, proc.stderr)
    if status:
        assert proc.stderr == stderr, proc.stderr
    return proc.stdout


def frames(disasm, mode):
    bodies = re.findall(r"<trout_touch_(\d+)>:\n(.*?)(?:\n\n|\Z)", disasm, re.S)
    measured = {}
    for size, body in bodies:
        # Include the return address and pushes, ignoring transient probe steps.
        head = body.split("testq")[0]
        if "__chkstk" in head:
            assert mode == "llvm" and re.search(r"subq\s+%rax, %rsp", head)
            amount = re.search(r"movl\s+\$(\w+), %eax", head)[1]
        else:
            amount = re.findall(r"subq\s+\$(\w+), %rsp", head)[-1]
        allocation = int(amount, 0)
        measured[int(size)] = 8 * (1 + head.count("pushq")) + allocation
        if allocation >= 4096:
            if mode == "llvm":
                assert "__chkstk" in head, head
            else:
                assert re.search(r"subq\s+\$(0x1000|4096), %rsp.*?movl\s+\$(0x0|0), \(%rsp\)", head, re.S), head
    assert sorted(measured) == SIZES, measured
    for boundary in [4096, 65536]:
        assert {boundary - 16, boundary, boundary + 16} <= set(measured.values()), measured
    return measured


def build(mode, cache):
    flags = ["--backend", "cranelift" if mode == "cranelift" else "llvm"]
    if mode == "thin":
        flags.append("--lto=thin")
    reports = {}
    for name, inputs in [("interop", ["--manifest", SRC / "ffi/trout.toml"]),
                         ("frames", [OUT / "frames.tr"]), ("shared", [SRC / "shared.tr"])]:
        obj = OUT / f"{mode}-{name}.obj"
        result = run(CLI, "build", "--json", "--cache-dir", cache, "--target", TARGET,
                     *flags, "-o", obj, *inputs)
        report = reports[name] = json.loads(result)
        assert not report["object_cache_hit"]
        if mode == "thin":
            assert obj.read_bytes().startswith(b"BC\xc0\xde")
            continue
        info = run("llvm-readobj", "--file-headers", "--sections", "--relocations",
                   "--symbols", "--unwind", obj)
        obj.with_suffix(".txt").write_text(info)
        asm = run("llvm-objdump", "-dr", "--no-show-raw-insn", obj)
        obj.with_suffix(".asm").write_text(asm)
        for expected in ["IMAGE_FILE_MACHINE_AMD64", "IMAGE_REL_AMD64_REL32",
                         "IMAGE_REL_AMD64_ADDR32NB", ".pdata", ".xdata", "RuntimeFunction"]:
            assert expected in info, (obj, expected)
        assert "chkstk_darwin" not in info
        if name == "interop":
            assert "trout_roundtrip" in info and "trout_unused" in info
            assert re.search(r"IMAGE_REL_AMD64_REL32\s+mix\b", info)
            assert not re.search(r"Name: trout\.ffi\.\S+[^}]*StorageClass: External", info)
        if name == "frames":
            report["frame_bytes"] = frames(asm, mode)
    return reports


def host():
    run("cl.exe", "/std:c11", "/O2", "/MD", "/c", "/Icrates/trout-rt-abi/include",
        f"/I{OUT}", SRC / "host.c", f"/Fo{OUT}/host.obj")
    run("clang", "--target=" + TARGET, "-c", SRC / "registers.S", "-o", OUT / "registers.obj")


def native(mode, reports):
    # Reuse the CLI's actual bundled staticlib and rustc's native link inputs.
    archive, = Path("target/debug/build").glob(f"trout-cli*/**/out/runtime/{TARGET}/runtime/trout_rt.lib")
    libs = (archive.parents[3] / "native-libs").read_text().split()
    exe = OUT / f"{mode}.exe"
    link_map = OUT / f"{mode}.map"
    run("lld-link", "/machine:x64", "/opt:ref", "/stack:1048576,4096", f"/map:{link_map}",
        f"/out:{exe}", OUT / "host.obj", OUT / "registers.obj",
        *(v["output_path"] for v in reports.values()), archive, *libs)
    symbols = link_map.read_bytes()
    assert b"trout_unused" not in symbols and b"trout_roundtrip" in symbols
    info = run("llvm-readobj", "--unwind", exe)
    assert "RuntimeFunction" in info
    exe.with_suffix(".txt").write_text(info)
    output = run(exe, "run", status=37)
    assert output == "win64\n4294967301\n", output
    traps = {}
    for name, code, reason in [("assert", 100, "assertion failed"),
                               ("req", 101, "FFI precondition (req) violated"),
                               ("nreq", 101, "FFI precondition (req) violated"),
                               ("ens", 102, "FFI postcondition (ens) violated")]:
        traps[name] = f"trout trap ({code}): {reason}\n"
        assert run(exe, name, status=code, stderr=traps[name]) == ""
    rows = [list(map(float, line.split())) for line in run(exe, "measure").splitlines()]
    assert len(rows) == 32
    costs = {}
    for key, raw in zip(["call_ns", "small_ns", "large_ns"], zip(*rows, strict=True), strict=True):
        samples = sorted(raw[2:])
        costs[key] = dict(raw=raw, warmups=2, median=statistics.median(samples), p95=samples[28])
    return dict(stdout=output, status=37, traps=traps, costs=costs)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    body = (SRC / "frame.tr").read_text()
    (OUT / "frames.tr").write_text("\n".join(body.replace("65536", str(n)).replace(
        "touch(", f"touch_{n}(") for n in SIZES))
    (OUT / "frames.h").write_text("#define EACH_FRAME(F) " + " ".join(f"F({n})" for n in SIZES) + "\n")
    results = dict(os=platform.platform(), cpu=platform.processor(),
                   msvc=os.getenv("VCToolsVersion"), sdk=os.getenv("WindowsSDKVersion"),
                   tools={t: run(t, "--version").splitlines()[0] for t in
                          ["rustc", "clang", "llvm-readobj", "llvm-objdump", "lld-link"]})
    if os.name == "nt":
        host()
    with tempfile.TemporaryDirectory() as cache:
        for mode in ["cranelift", "llvm", "thin"]:
            reports = results[mode] = build(mode, cache)
            if os.name == "nt":
                reports["native"] = native(mode, reports)
            (OUT / "differential.json").write_text(json.dumps(results, indent=2))
            print(mode, json.dumps(reports), flush=True)
