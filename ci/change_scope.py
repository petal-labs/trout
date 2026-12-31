#!/usr/bin/env python3
"""Decide which CI jobs a change needs, from the paths it touches.

Prints `code=` and `book=` lines for `$GITHUB_OUTPUT`. Only `docs/` and Markdown files in the
repository root count as documentation. Every other path runs the full suite, including
`skills/trout/SKILL.md`, whose examples are compiled by the tests. If the base commit is unknown,
everything runs.
"""
import subprocess
import sys


def scope(paths):
    paths = [p for p in paths if p]
    code = not paths or any(not is_documentation(p) for p in paths)
    book = any(p.startswith("docs/book/") for p in paths)
    return {"code": code, "book": book}


def is_documentation(path):
    return path.startswith("docs/") or ("/" not in path and path.endswith(".md"))


def changed_paths(base):
    if not base or set(base) == {"0"}:
        return []
    # Without --no-renames, moving a source file into docs/ would show only its new path.
    diff = subprocess.run(
        ["git", "diff", "--name-only", "--no-renames", "-z", base, "HEAD"],
        capture_output=True, text=True)
    if diff.returncode:
        print(f"cannot diff against {base}, running everything: {diff.stderr.strip()}", file=sys.stderr)
        return []
    return diff.stdout.split("\0")


if __name__ == "__main__":
    result = scope(changed_paths(sys.argv[1] if len(sys.argv) > 1 else ""))
    for name, value in result.items():
        print(f"{name}={str(value).lower()}")
