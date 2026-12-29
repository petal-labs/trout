"""Compare native checkouts to the same lock bytes. No network, feed or signing key."""
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
import shutil
from statistics import median
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter_ns

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "ci/fixtures/packages"
OUT = ROOT / "target/portable-packages"
CLI = ROOT / "target/debug" / ("trout.exe" if os.name == "nt" else "trout")
LP = "x86_64-unknown-linux-gnu"
LLP = "x86_64-pc-windows-msvc"
EXPECTED = {
    "trout.lock": "5025b18ab29e38cda2f8c9b90e915c3c20e8301cafbbb3ea3bdc64e66bcfabef",
    LP: "614f3e55f884cd1c1afa4a7b6769c73a6444924b47c46ac9a7c382c10ea161a8",
    LLP: "dfca69e4b1b6dd1b46fbc88f46aac30e0ba5f50e1154a53806c3386875cad665",
}
MEMBER = "apps/client/trout.toml"


def checkout(root, newline):
    for src in SOURCE.rglob("*"):
        if src.is_file():
            path = root / src.relative_to(SOURCE)
            path.parent.mkdir(parents=True, exist_ok=True)
            text = src.read_bytes().replace(b"\r\n", b"\n")
            path.write_bytes(text.replace(b"\n", newline))


def timed(fn):
    start = perf_counter_ns()
    fn()
    return (perf_counter_ns() - start) / 1e6


def exercise(base, mode):
    root = base / ("Trout " + mode)
    checkout(root, b"\r\n" if mode == "CRLF" else b"\n")
    default_cache = base / "cache"

    def run(*args, cache=default_cache, fail=None):
        env = dict(os.environ, TROUT_CACHE_DIR=str(cache))
        p = subprocess.run([CLI, *args], cwd=root, env=env, capture_output=True,
                           text=True, encoding="utf-8", timeout=120)
        if fail:
            assert p.returncode and fail in p.stderr, (args, p.stdout, p.stderr)
        else:
            assert p.returncode == 0, (args, p.stdout, p.stderr)
        return p.stdout

    def fetch(*flags, **kwargs):
        run("fetch", "--offline", "--manifest", "trout.toml", *flags, **kwargs)

    def spec(target):
        run("spec", "lock", "--manifest", MEMBER, "--locked", "--offline",
            "--target", target, "-o", "trout.lock.spec")
        return (root / "trout.lock.spec").read_bytes()

    def build(cache, name):
        return json.loads(run("build", "--offline", "--locked", "--manifest",
                              MEMBER, "--json", "-o", name, cache=cache))

    fetch()
    lock = root / "trout.lock"
    data = {"trout.lock": lock.read_bytes(), LP: spec(LP), LLP: spec(LLP)}
    hashes = {k: sha256(v).hexdigest() for k, v in data.items()}
    print(mode, hashes, flush=True)
    assert hashes == EXPECTED
    assert all(b"\r" not in v and str(root).encode() not in v for v in data.values())
    assert b'apps/client/src/main.tr' in data[LP]
    for target in (LP, LLP):
        run("verify", "--strict", "--locked", "--offline", "--manifest", MEMBER,
            "--target", target)
    # Format the original CRLF checkout after computing both hashes.
    run("fmt", "--manifest", "trout.toml")
    sources = {p: p.read_bytes() for p in root.rglob("*.tr")}
    assert all(b"\r" not in text for text in sources.values())
    assert b'"first\\r\\nsecond"' in sources[root / "apps/client/src/main.tr"]
    run("fmt", "--manifest", "trout.toml")
    assert all(p.read_bytes() == text for p, text in sources.items())
    run("fmt", "--check", "--manifest", "trout.toml")
    fetch("--locked")
    assert spec(LP) == data[LP] and lock.read_bytes() == data["trout.lock"]

    # Change only separator spelling and redundant dot segments.
    for path in root.rglob("trout.toml"):
        path.write_bytes(path.read_bytes().replace(b"\\\\", b"/").replace(b'"./', b'"'))
    fetch("--locked")
    assert spec(LP) == data[LP] and lock.read_bytes() == data["trout.lock"]

    # Change a contract, then restore it and independently change a dependency.
    contract = root / "apps/client/src/main.spec.tr"
    contract.write_bytes(sources[contract].replace(b"ret == 0", b"ret >= 0"))
    fetch("--locked", fail="L0201")
    assert lock.read_bytes() == data["trout.lock"]
    fetch()
    assert spec(LP) != data[LP]
    contract.write_bytes(sources[contract])
    dependency = root / "dep/src/lib.tr"
    dependency.write_bytes(sources[dependency].replace(b"41", b"42"))
    fetch()
    assert lock.read_bytes() != data["trout.lock"]
    dependency.write_bytes(sources[dependency])
    fetch()
    assert lock.read_bytes() == data["trout.lock"]

    moved = base / "relocated project"
    root.rename(moved)
    root = moved
    lock = root / "trout.lock"
    assert spec(LP) == data[LP] and spec(LLP) == data[LLP]
    samples = {"cold_fetch": [], "warm_fetch": [], "locked": [], "publish_4": []}
    warm = []
    concurrent = []
    for i in range(7):
        cache = base / f"cache-{i}"
        lock.unlink()
        samples["cold_fetch"].append(timed(lambda: fetch(cache=cache)))
        samples["warm_fetch"].append(timed(lambda: fetch(cache=cache)))
        samples["locked"].append(timed(lambda: fetch("--locked", cache=cache)))
        with ThreadPoolExecutor(max_workers=4) as pool:
            def publish():
                concurrent.extend(pool.map(lambda n: build(cache, f"worker-{n}.o"), range(4)))
            samples["publish_4"].append(timed(publish))
        assert len({(root / f"worker-{n}.o").read_bytes() for n in range(4)}) == 1
        warm.append(build(cache, "warm.o"))
        assert not list(cache.rglob("*.tmp"))
    hits = sum(row["object_cache_hit"] for row in warm)
    assert hits == len(warm), warm
    run("vendor", "--offline", "--locked", "--manifest", "trout.toml")
    shutil.rmtree(root / "dep")
    exe = root / ("app.exe" if os.name == "nt" else "app")
    run("build", "--bin", "--offline", "--locked", "--manifest", MEMBER,
        "-o", str(exe), cache=base / "fresh")
    subprocess.run([exe], cwd=root, check=True, timeout=30)
    assert lock.read_bytes() == data["trout.lock"]
    assert not list(root.rglob("*.tmp-*"))

    # Time a separate formatting workload so generated files never enter the locks.
    many = root / "many"
    many.mkdir()
    files = [many / f"sample{i}.tr" for i in range(256)]
    samples["format_256"] = []
    for _ in range(7):
        for i, path in enumerate(files):
            path.write_bytes(f"// text\r\nfn sample{i}(){{}}\r\n".encode())
        samples["format_256"].append(timed(lambda: run("fmt", "--manifest", "trout.toml")))
    run("fmt", "--check", "--manifest", "trout.toml")
    times = {name: round(median(v), 3) for name, v in samples.items()}
    result = dict(host=platform.platform(), cpu=platform.processor(), hashes=hashes,
                  compiler=sha256(CLI.read_bytes()).hexdigest(), mode=mode,
                  median_ms=times, samples_ms=samples, warm_hits=hits, warm_checks=len(warm),
                  writers=len(concurrent), writer_hits=sum(r["object_cache_hit"] for r in concurrent),
                  publication_failures=0)
    print(mode, times, f"warm hits {hits}/{len(warm)}, {len(concurrent)} writers, 0 failures")
    (OUT / f"{mode}.json").write_text(json.dumps(result, indent=2), encoding="utf-8")


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    for mode in ("LF", "CRLF"):
        with TemporaryDirectory() as directory:
            exercise(Path(directory), mode)
