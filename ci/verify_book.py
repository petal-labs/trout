#!/usr/bin/env python3
"""Extract, format-check, verify, and execute every Trout listing in docs/book/."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BOOK_SRC = ROOT / "docs/book/src"
TROUT = Path(os.environ.get("TROUT_BIN", ROOT / "target/debug/trout")).resolve()

FENCE_RE = re.compile(r"^```trout([^\n]*)\n(.*?)^```\s*$", re.MULTILINE | re.DOTALL)


def run_trout(*args):
    return subprocess.run(
        [str(TROUT), *args],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


def verify_summary_links():
    summary = (BOOK_SRC / "SUMMARY.md").read_text(encoding="utf-8")
    linked = re.findall(r"\(\./([^)]+\.md)\)", summary)
    if not linked:
        raise AssertionError("docs/book/src/SUMMARY.md must link to chapter files")
    for rel in linked:
        target = BOOK_SRC / rel
        if not target.is_file():
            raise AssertionError(f"SUMMARY.md references missing chapter: {rel}")
    return linked


def main() -> int:
    if not TROUT.is_file():
        print(f"error: trout binary not found at {TROUT} (build trout-cli first)", file=sys.stderr)
        return 1

    linked = verify_summary_links()
    md_files = sorted(p for p in BOOK_SRC.rglob("*.md") if p.name != "SUMMARY.md")
    if not md_files:
        print("error: no chapter markdown files found in docs/book/src", file=sys.stderr)
        return 1

    total_blocks = 0
    verified_blocks = 0
    compile_fail_blocks = 0
    tested_blocks = 0
    executed_blocks = 0

    with tempfile.TemporaryDirectory(prefix="trout_book_") as tmp_name:
        tmp = Path(tmp_name)
        for md in md_files:
            rel = md.relative_to(ROOT)
            text = md.read_text(encoding="utf-8")
            for idx, match in enumerate(FENCE_RE.finditer(text), start=1):
                total_blocks += 1
                raw_tags = match.group(1).strip()
                tags = {t.strip() for t in raw_tags.split(",") if t.strip()}
                code = match.group(2)
                if "ignore" in tags:
                    print(f"FAIL {rel} block #{idx}: `ignore` blocks are forbidden in docs/book/", file=sys.stderr)
                    return 1

                sample = tmp / f"{md.stem}_{idx}.tr"
                sample.write_text(code, encoding="utf-8")

                # 1. Every listing (including compile-fail) must be canonically formatted.
                fmt = run_trout("fmt", "--check", str(sample))
                if fmt.returncode != 0:
                    print(
                        f"FAIL {rel} block #{idx}: `trout fmt --check` failed\n{fmt.stderr}\n{fmt.stdout}",
                        file=sys.stderr,
                    )
                    return 1

                if "compile-fail" in tags:
                    chk = run_trout("check", "--strict", str(sample))
                    ver = run_trout("verify", "--strict", str(sample))
                    if chk.returncode == 0 and ver.returncode == 0:
                        print(
                            f"FAIL {rel} block #{idx}: marked `compile-fail` but passed check & verify",
                            file=sys.stderr,
                        )
                        return 1
                    compile_fail_blocks += 1
                    print(f"  ok  {rel} #{idx} (compile-fail verified)")
                    continue

                # 2. Strict static check + formal verification
                chk = run_trout("check", "--strict", str(sample))
                if chk.returncode != 0:
                    print(
                        f"FAIL {rel} block #{idx}: `trout check --strict` failed\n{chk.stderr}\n{chk.stdout}",
                        file=sys.stderr,
                    )
                    return 1

                ver = run_trout("verify", "--strict", str(sample))
                if ver.returncode != 0:
                    print(
                        f"FAIL {rel} block #{idx}: `trout verify --strict` failed\n{ver.stderr}\n{ver.stdout}",
                        file=sys.stderr,
                    )
                    return 1
                verified_blocks += 1

                # 3. Execute `@test` / `@sim_test` suites if present
                if "@test" in code or "@sim_test" in code:
                    tst = run_trout("test", "--json", str(sample))
                    if tst.returncode != 0:
                        print(
                            f"FAIL {rel} block #{idx}: `trout test` failed\n{tst.stderr}\n{tst.stdout}",
                            file=sys.stderr,
                        )
                        return 1
                    tested_blocks += 1

                # 4. Execute `fn main()` if present
                if re.search(r"\bfn\s+main\s*\(", code):
                    run = run_trout("run", "--json", str(sample))
                    if run.returncode != 0:
                        print(
                            f"FAIL {rel} block #{idx}: `trout run` failed\n{run.stderr}\n{run.stdout}",
                            file=sys.stderr,
                        )
                        return 1
                    executed_blocks += 1

                print(f"  ok  {rel} #{idx}")

    if total_blocks == 0:
        print("error: found 0 ```trout code blocks in docs/book/src", file=sys.stderr)
        return 1

    print(
        f"docs/book verification passed: {len(linked)} chapters, {total_blocks} Trout listings "
        f"({verified_blocks} verified, {tested_blocks} tested, {executed_blocks} executed, "
        f"{compile_fail_blocks} compile-fail)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
