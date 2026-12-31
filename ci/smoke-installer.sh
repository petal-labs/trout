#!/usr/bin/env bash
# Exercise the public installer against the release job's local bundle.
set -euo pipefail
archive=${1:?expected release archive}
archive="$(cd "$(dirname "$archive")" && pwd)/$(basename "$archive")"
installer=$(cd "$(dirname "$0")/.." && pwd)/install.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOME="$work/test home" FIXTURE="$work/assets"
mkdir -p "$FIXTURE" "$work/mock-bin"
name=$(basename "$archive")
cp "$archive" "$FIXTURE/$name"
cp "$archive.sha256" "$FIXTURE/SHA256SUMS.txt"
version=${name#trout-}
export EXPECTED_TAG=${version%%-*} EXPECTED_ARCHIVE="$name"
# Only substitute the two exact HTTPS URLs this release should request.
cat > "$work/mock-bin/curl" <<'MOCK'
#!/bin/sh
set -eu
while [ "$#" -gt 3 ]; do shift; done
[ "$2" = -o ]
case "$1" in
  "https://github.com/petal-labs/trout/releases/latest/download/SHA256SUMS.txt") asset=SHA256SUMS.txt ;;
  "https://github.com/petal-labs/trout/releases/download/$EXPECTED_TAG/$EXPECTED_ARCHIVE") asset=$EXPECTED_ARCHIVE ;;
  *) exit 22 ;;
esac
cp "$FIXTURE/$asset" "$3"
MOCK
chmod +x "$work/mock-bin/curl"
export PATH="$work/mock-bin:$HOME/.local/bin:$PATH"
sh "$installer"
sh "$installer"
trout doctor --json | python3 -c 'import json, sys; assert json.load(sys.stdin)["ok"]'
printf 'corruption' >> "$FIXTURE/$name"
if sh "$installer"; then echo 'installer accepted damaged download' >&2; exit 1; fi
trout --version
