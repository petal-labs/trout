#!/usr/bin/env bash
# Install the exact solver whose Alethe output the live proof tests exercise.
set -euo pipefail
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    asset=cvc5-Linux-x86_64-static
    digest=1060daaf507edef9d0a68e399cfc0e9038150bccb9e2d34d081d50a7687544d2 ;;
  Darwin-arm64)
    asset=cvc5-macOS-arm64-static
    digest=172b6ff70662184725aedf64b0189a870cc7562aca1bad9cd0ec92f682edb3af ;;
  *) echo "Unsupported solver host" >&2; exit 1 ;;
esac
cd "$RUNNER_TEMP"
curl --fail --silent --show-error --location --retry 3 \
  "https://github.com/cvc5/cvc5/releases/download/cvc5-1.3.2/$asset.zip" -o "$asset.zip"
echo "$digest  $asset.zip" | shasum -a 256 --check
unzip -qo "$asset.zip" "$asset/bin/cvc5"
"$asset/bin/cvc5" --version
echo "$RUNNER_TEMP/$asset/bin" >> "$GITHUB_PATH"
