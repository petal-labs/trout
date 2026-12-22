"""CI gates for Trout's trusted kernel and per-crate line coverage."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
CORE = ("trout-kernel", "trout-check", "trout-verify", "trout-mir")
MIN_PERCENT = 85
KERNEL_LIMIT = 5_000


def check_tcb(root, packages):
    errors = []
    workspace = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]
    lint = workspace.get("lints", {}).get("rust", {}).get("unsafe_code")
    level = lint.get("level") if isinstance(lint, dict) else lint
    if level != "forbid":
        errors.append("workspace must forbid unsafe_code")
    for package in packages:
        manifest = tomllib.loads(Path(package["manifest_path"]).read_text())
        if manifest.get("lints", {}).get("workspace") is not True:
            errors.append(f"{package['name']} must inherit the workspace unsafe_code forbid lint")

    kernel = next(p for p in packages if p["name"] == "trout-kernel")
    lock = tomllib.loads((root / "Cargo.lock").read_text())["package"]
    locked = next(p for p in lock if p["name"] == kernel["name"] and "source" not in p)
    if kernel["dependencies"] or locked.get("dependencies"):
        errors.append("trout-kernel must have zero declared and locked dependencies")
    directory = Path(kernel["manifest_path"]).parent
    lines = sum(len(p.read_bytes().splitlines()) for p in directory.rglob("*.rs"))
    print(f"trout-kernel: {lines} Rust source lines")
    if lines >= KERNEL_LIMIT:
        errors.append(f"trout-kernel must have fewer than {KERNEL_LIMIT} lines")
    return errors


def check_coverage(files):
    errors = []
    for crate in CORE:
        src = ROOT / "crates" / crate / "src"
        rows = [f["summary"]["lines"] for f in files if Path(f["filename"]).resolve().is_relative_to(src)]
        count = sum(r["count"] for r in rows)
        covered = sum(r["covered"] for r in rows)
        if count:
            print(f"{crate}: {covered}/{count} lines ({100 * covered / count:.2f}%)")
        if not count or 100 * covered < MIN_PERCENT * count:
            errors.append(f"{crate} requires measured line coverage >= {MIN_PERCENT}%")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--coverage", type=Path, help="check a cargo-llvm-cov JSON summary")
    args = parser.parse_args()
    if args.coverage:
        files = json.loads(args.coverage.read_text())["data"][0]["files"]
        errors = check_coverage(files)
    else:
        meta = subprocess.check_output(["cargo", "metadata", "--format-version", "1",
                                        "--no-deps", "--locked"], cwd=ROOT)
        errors = check_tcb(ROOT, json.loads(meta)["packages"])
    for error in errors:
        print(error, file=sys.stderr)
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
