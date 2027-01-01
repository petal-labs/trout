"""End-to-end native CLI checks. Run from the repo root after cargo build -p trout-cli."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import struct
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-pc-windows-msvc"
SUFFIX = "_" + TARGET.upper().replace("-", "_")
PROJECT = ("--manifest", "trout.toml")
MODES = {"cranelift": (), "llvm": ("--release",), "thin": ("--release", "--lto=thin")}
MAIN = """use value::answer

fn main() ! IO {
    println(answer())
}

@test
fn positive() {
    assert(answer() > 0)
}

@sim_test
fn seeded() {
    assert(true)
}
"""
NETWORK = """use std::net

fn main() -> i64 ! Net {
    pool p = StackPool::fixed(4096)
    let server = match net::listen(mut p, "127.0.0.1:0") {
        Ok(s) => s,
        Err(_) => return 1,
    }
    if net::close_listener(move server) { 0 } else { 2 }
}
"""


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def pe_symbols(path):
    image = path.read_bytes()
    assert image[:2] == b"MZ", path
    offset, = struct.unpack_from("<I", image, 60)
    signature, machine, _, _, _, symbols = struct.unpack_from("<4sHHIII", image, offset)
    assert (signature, machine) == (b"PE\0\0", 0x8664), path
    # PE32+ SizeOfStackReserve follows the signature and COFF header.
    reserve, = struct.unpack_from("<Q", image, offset + 24 + 72)
    assert reserve >= 8 * 1024 * 1024, (path, reserve)
    return symbols


class Project:
    def __init__(self, root, evidence):
        self.root = root
        self.cli = root / "trout.exe"
        shutil.copyfile(ROOT / "target/debug/trout.exe", self.cli)
        self.scratch = root / "temporary files"
        self.scratch.mkdir()
        self.trace = root / "trace.jsonl"
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("TROUT_")}
        self.env.update(TMP=str(self.scratch), TEMP=str(self.scratch), TROUT_HOME=str(root / "home"),
                        TROUT_LINK_TRACE=str(self.trace))
        self.evidence = evidence
        self.write("trout.toml", '[package]\nname = "demo"\nversion = "0.1.0"\nentry = "src/main.tr"\n')
        self.write("src/main.tr", MAIN)
        self.edit(41)

    def write(self, name, body):
        path = self.root / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(body, encoding="utf-8")

    def edit(self, value):
        self.write("src/value.tr", f"pub fn answer() -> i64 {{ {value} }}\n")

    def cache(self, name):
        self.cache_dir = self.root / name
        self.env["TROUT_CACHE_DIR"] = str(self.cache_dir)

    def run(self, *args, code=0, env=None, program=None):
        cmd = list(map(str, [program or self.cli, *args]))
        print("+", *cmd, flush=True)
        self.trace.unlink(missing_ok=True)
        start = time.perf_counter_ns()
        out = subprocess.run(cmd, cwd=self.root, capture_output=True, timeout=120,
                             env=self.env | (env or {}), encoding="utf-8", errors="replace")
        elapsed_us = (time.perf_counter_ns() - start) // 1000
        self.links = []
        if self.trace.exists():
            self.links = [json.loads(line) for line in self.trace.read_text(encoding="utf-8").splitlines()]
        self.evidence["commands"].append(dict(cmd=cmd, wall_us=elapsed_us, status=out.returncode,
                                               links=self.links, stderr=out.stderr))
        assert out.returncode == code, (cmd, out.returncode, out.stdout, out.stderr)
        for base in (self.scratch, self.root):
            assert not list(base.glob("trout_native_*")), base
        return out

    def report(self, command, *args, **kwargs):
        out = self.run(command, "--json", *args, **kwargs)
        result = json.loads(out.stdout)
        self.evidence["commands"][-1]["result"] = result
        return result

    def execute(self, path, stdout, code=0):
        pe_symbols(path)
        out = self.run(program=path, code=code)
        assert (out.stdout, out.stderr) == (stdout, ""), (out.stdout, out.stderr)


def check_link(p, mode):
    link, = p.links
    assert "lld-link" in link["linker"].lower(), link
    assert link["archive_us"] >= 0 and link["link_us"] >= 0
    switches = [arg.lower() for arg in link["args"]]
    assert ("/opt:lldlto=3" in switches) == (mode == "thin"), switches


def diagnostic_trials(p, mode, flags):
    # Independent object and binary caches. compile_us for an object measures
    # lookup/codegen, while archive and link times come from the linker trace.
    for kind in ("object", "binary"):
        p.cache(f"{mode} {kind} cache")
        for phase, value, hit in [("cold", 41, False), ("warm", 41, True),
                                  ("edit", 42, False), ("warm-edit", 42, True)]:
            if not hit:
                p.edit(value)
            output = p.root / ("a.exe" if kind == "binary" else "answer 雪.obj")
            args = ("--bin",) if kind == "binary" else ("-o", output)
            result = p.report("build", *args, *flags, "--cache-dir", p.cache_dir, *PROJECT)
            p.evidence["commands"][-1].update(phase=phase, mode=mode)
            assert result["artifact_kind"] == kind and result["object_cache_hit"] == hit, result
            assert result["backend"] == ("cranelift" if mode == "cranelift" else "llvm")
            assert result["lto"] == ("thin" if mode == "thin" else "off")
            assert p.root / result["output_path"] == output and output.stat().st_size == result["size_bytes"]
            if kind == "object":
                assert not p.links
                assert output.read_bytes().startswith(b"BC\xc0\xde" if mode == "thin" else b"\x64\x86")
            else:
                check_link(p, mode)
                p.execute(output, f"{value}\n")


def commands(p):
    p.cache("command cache")
    p.edit(42)
    default = p.report("build", *PROJECT)
    assert default["output_path"] == "a.obj" and (p.root / "a.obj").read_bytes()[:2] == b"\x64\x86"
    ir = p.run("build", "--release", "--emit-ir", *PROJECT).stdout
    assert TARGET in ir and "trout_main" in ir and not p.links, ir[:500]
    for mode, flags in MODES.items():
        for _ in range(2):
            run = p.report("run", *flags, *PROJECT)
            check_link(p, mode)
            assert (run["stdout"], run["exit_code"], run["stderr"]) == ("42\n", 0, "")
            test = p.report("test", *flags, "--seed", "77", *PROJECT)
            check_link(p, mode)
            assert test["ok"] and (test["passed"], test["failed"]) == (2, 0), test
            cases = {case["kind"]: case for case in test["tests"]}
            assert cases["unit"]["exit_code"] == 0
            assert cases["sim"]["deterministic"] and cases["sim"]["seed"] == "0x4d"
        p.write("fail.tr", "@test\nfn fails() { assert_eq(2 + 2, 5) }\n@test\nfn next_test() { assert(true) }\n")
        fail = p.report("test", *flags, "fail.tr", code=1)
        assert not fail["ok"] and (fail["passed"], fail["failed"]) == (1, 1), fail
        failed, = [case for case in fail["tests"] if case["status"] == "fail"]
        assert failed["exit_code"] == 100 and "assertion failed" in failed["stderr"]
    sim = p.report("sim", "--seed", "77")
    assert sim["deterministic"] and sim == p.report("sim", "--seed", "77")
    bench = p.report("bench", "--iters", "2", *PROJECT)
    assert bench["parity_ok"] and bench["iterations"] == 2
    # Reuse the integer entry and 64-bit output from the #250 C harness.
    fixture = ROOT / "ci/win64/shared.tr"
    for flags in MODES.values():
        exe = p.root / "explicit 雪.exe"
        p.report("build", "--bin", "--target", TARGET, *flags, "-o", exe, fixture)
        p.execute(exe, "win64\n4294967301\n", code=37)
    run = p.report("run", fixture, code=37)
    assert run["exit_code"] == 37 and run["stdout"] == "win64\n4294967301\n"


def sizes(p):
    p.write("network.tr", NETWORK)
    for name, expected in (("noop", ""), ("hello", "hello world\n"), ("network", "")):
        src = p.root / "network.tr" if name == "network" else ROOT / f"benchmarks/trout/{name}.tr"
        for symbols in (False, True):
            exe = p.root / f"{name}-{symbols}.exe"
            flags = ["--symbols"] if symbols else []
            result = p.report("build", "--bin", "--release", *flags, "-o", exe, src)
            count = pe_symbols(exe)
            assert (count > 0) == symbols, (name, symbols, count)
            p.execute(exe, expected)
            p.evidence["sizes"].append(dict(fixture=name, symbols=symbols,
                                             coff_symbols=count, bytes=result["size_bytes"]))


def overrides_and_failures(p):
    p.cache("isolated cache")
    exe = p.root / "existing output.exe"
    build = ("--bin", "-o", exe, *PROJECT)
    p.report("build", *build)
    p.execute(exe, "42\n")
    runtime, = (p.cache_dir / "runtime").glob("*/trout_rt.lib")
    archive_hash = digest(runtime)
    assert archive_hash == runtime.parent.name
    p.evidence["runtime_sha256"] = archive_hash
    # Preserve length to catch checks which only compare file sizes.
    with runtime.open("r+b") as f:
        f.write(b"damaged!")
    p.report("build", *build)
    assert digest(runtime) == archive_hash
    p.execute(exe, "42\n")
    original = digest(exe)
    p.edit(43)

    missing = p.root / "absent"
    missing.mkdir()
    linker = str(missing / "lld-link.exe")
    p.write("wrong.lib", "not a COFF archive")
    wrong = str(p.root / "wrong.lib")
    for name, value, reason in [
        ("TROUT_WINDOWS_SDK", str(missing), "windows sdk"),
        ("TROUT_MSVC_ROOT", str(missing), "msvc"),
        ("TROUT_LINKER", linker, "lld-link"),
    ]:
        bad = p.report("doctor", code=1, env={name: value})
        assert not bad["ok"] and reason in bad["thin_lto"]["detail"].lower(), bad
    bad = p.report("doctor", code=1, env={"TROUT_CC": str(missing / "clang.exe")})
    assert not bad["ok"] and not bad["c_compiler"]["ok"]
    for args, env, reason in [
        (("--runtime-archive", wrong), {}, "archive"),
        (("--target", "x86_64-pc-windows-gnu"), {}, "unsupported target"),
        ((), {"TROUT_LINKER": linker}, "lld-link"),
        ((), {"TROUT_WINDOWS_SDK": str(missing)}, "windows sdk"),
    ]:
        out = p.run("build", *build, *args, code=1, env=env)
        assert reason in out.stderr.lower() and digest(exe) == original, out.stderr
    # A stale successful program must never run on a link failure.
    failed = p.run("run", *PROJECT, env={"TROUT_LINKER": linker}, code=1)
    assert not failed.stdout and "lld-link" in failed.stderr.lower()
    with exe.open("rb"):  # Windows denies delete-sharing on normal open handles.
        out = p.run("build", *build, code=1)
        assert "existing output.exe" in out.stderr and digest(exe) == original, out.stderr
    p.report("build", *build)
    p.execute(exe, "43\n")

    external = p.root / "external 雪.lib"
    shutil.copyfile(runtime, external)
    good = {"TROUT_LINKER": shutil.which("lld-link.exe"), "TROUT_RUNTIME_ARCHIVE": str(external)}
    bad = {"TROUT_LINKER": linker, "TROUT_RUNTIME_ARCHIVE": wrong}
    for higher, options in [(good, ()), (bad, ("--linker", good["TROUT_LINKER"], "--runtime-archive", external))]:
        env = bad | {name + SUFFIX: value for name, value in higher.items()}
        p.report("build", *build, *options, env=env)
        link, = p.links
        assert external in [Path(arg) for arg in link["args"]], link
        p.execute(exe, "43\n")

    # Exceed CreateProcessW's command-line limit without exceeding MAX_PATH.
    search = p.root / "extra libs 雪"
    search.mkdir()
    flag = f'/libpath:"{search}" '
    repeats = 35000 // len(flag) + 1
    p.write("sysroot/link-libs.txt", flag * repeats + "kernel32.lib\n")
    p.report("build", *build, "--sysroot", p.root / "sysroot")
    link, = p.links
    assert link["args"].count(f"/libpath:{search}") == repeats
    p.execute(exe, "43\n")
    for option in ([], ["--force"]):
        installed = json.loads(p.run("setup", "sysroot", TARGET, "--runtime-archive", external,
                                     "--json", *option).stdout)
        archive = Path(installed["runtime_archive"])
        assert archive.name == "trout_rt.lib" and digest(archive) == archive_hash
    p.report("build", *build)
    assert str(archive) in p.links[0]["args"]
    p.execute(exe, "43\n")


def summary(evidence):
    print("Windows link diagnostics (hosted runner, microseconds)", evidence["shell"],
          evidence["os"], evidence["tools"], "MSVC", evidence["msvc"], "SDK", evidence["sdk"])
    print("mode phase kind wall_us compile_us archive_us link_us")
    for row in evidence["commands"]:
        if "phase" in row:
            result = row["result"]
            link = next(iter(row["links"]), {})
            print(row["mode"], row["phase"], result["artifact_kind"], row["wall_us"],
                  result["compile_us"], link.get("archive_us", "-"), link.get("link_us", "-"))
        elif len(row["cmd"]) > 1 and row["cmd"][1] in ("run", "test", "bench") and row["status"] == 0:
            print(" ".join(row["cmd"][1:]), "wall_us", row["wall_us"])
    print("Release PE sizes in bytes", json.dumps(evidence["sizes"]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("shell", choices=("standard", "developer"))
    shell = parser.parse_args().shell
    assert os.name == "nt" and bool(os.getenv("VSCMD_VER")) == (shell == "developer")
    report = ROOT / f"target/win64/link-{shell}.json"
    report.parent.mkdir(exist_ok=True, parents=True)
    evidence = dict(os=platform.platform(), cpu=platform.processor(), shell=shell,
                    revision=os.getenv("GITHUB_SHA"), commands=[], sizes=[],
                    msvc=os.getenv("VCToolsVersion"), sdk=os.getenv("WindowsSDKVersion"),
                    tools={name: subprocess.check_output([name, "--version"], text=True).splitlines()[0]
                           for name in ("rustc", "clang", "lld-link")})
    try:
        with tempfile.TemporaryDirectory(prefix="Trout 雪 ") as directory:
            p = Project(Path(directory), evidence)
            evidence["compiler_sha256"] = digest(p.cli)
            p.cache("doctor")
            doctor = p.report("doctor")
            assert doctor["host_target"] == TARGET and doctor["ok"] and doctor["thin_lto"]["ok"], doctor
            for mode, flags in MODES.items():
                diagnostic_trials(p, mode, flags)
            commands(p)
            sizes(p)
            overrides_and_failures(p)
    finally:
        report.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
        summary(evidence)
        print("Recorded", report)


if __name__ == "__main__":
    main()
