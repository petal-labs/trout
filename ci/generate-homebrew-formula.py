#!/usr/bin/env python3
"""Generate the Homebrew formula (Formula/trout.rb) for petal-labs/homebrew-tap."""
import argparse
from pathlib import Path
import re
import sys

HEX64_RE = re.compile(r"^[0-9a-f]{64}$")

TEMPLATE = """\
class Trout < Formula
  desc "Agentic-first, zero-GC systems language with formal contracts and deterministic pools"
  homepage "https://github.com/petal-labs/trout"
  version "{version}"
  license any_of: ["Apache-2.0", "MIT"]

  on_macos do
    on_arm do
      url "{base_url}/trout-v{version}-aarch64-apple-darwin.tar.gz"
      sha256 "{darwin_arm64_sha256}"
    end
  end

  on_linux do
    on_intel do
      url "{base_url}/trout-v{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "{linux_x86_64_sha256}"
    end
  end

  def install
    bin.install "bin/trout"
    lib.install "lib/libtrout_rt.a"
    include.install "include/trout_rt.h"
    (share/"trout/std").install Dir["share/trout/std/*.tr"]
    (share/"trout/skills/trout").install "share/trout/skills/trout/SKILL.md"
  end

  def caveats
    <<~EOS
      Verify your C compiler and ThinLTO toolchain:
        trout doctor
      Optional — install the pinned Tier 1 SMT solver (cvc5 1.3.2) into ~/.trout/bin:
        trout setup cvc5
      Read the built-in offline language & tooling guide:
        trout guide
    EOS
  end

  test do
    assert_match "trout {version}", shell_output("#{{bin}}/trout --version")
    system bin/"trout", "new", "brew_smoke"
    system bin/"trout", "verify", "--manifest", "brew_smoke/trout.toml"
    system bin/"trout", "test", "--manifest", "brew_smoke/trout.toml"
  end
end
"""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release version (e.g. 0.2.0 or v0.2.0)")
    parser.add_argument("--linux-sha256", required=True, help="SHA-256 of linux x86_64 archive")
    parser.add_argument("--darwin-sha256", required=True, help="SHA-256 of macOS arm64 archive")
    parser.add_argument(
        "--base-url",
        default=None,
        help="Release download base URL (defaults to GitHub Release tag URL)",
    )
    parser.add_argument("-o", "--output", type=Path, help="Output file path (stdout if omitted)")
    args = parser.parse_args()

    version = args.version.lstrip("v")
    for label, digest in [("linux", args.linux_sha256), ("darwin", args.darwin_sha256)]:
        if not HEX64_RE.match(digest):
            print(f"error: invalid {label} sha256 `{digest}`", file=sys.stderr)
            return 1

    base_url = (
        args.base_url.rstrip("/")
        if args.base_url
        else f"https://github.com/petal-labs/trout/releases/download/v{version}"
    )
    formula = TEMPLATE.format(
        version=version,
        base_url=base_url,
        linux_x86_64_sha256=args.linux_sha256,
        darwin_arm64_sha256=args.darwin_sha256,
    )
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(formula, encoding="utf-8")
    else:
        sys.stdout.write(formula)
    return 0


if __name__ == "__main__":
    sys.exit(main())
