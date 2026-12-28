#!/usr/bin/env bash
# Package a self-contained Trout release archive for the current host target.
# Usage: bash ci/package-release.sh <version> <out_dir> [--profile release|debug]
set -euo pipefail

VERSION="${1:-0.2.0}"
VERSION="${VERSION#v}"
OUT_DIR="${2:-dist}"
PROFILE="${3:-release}"
if [[ "$PROFILE" == "--profile" ]]; then
  PROFILE="${4:-release}"
fi

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)  TARGET="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64) TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin-arm64)  TARGET="aarch64-apple-darwin" ;;
  *) echo "error: unsupported release host $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ "$PROFILE" == "release" ]]; then
  cargo build --locked --release -p trout-cli
  cargo build --locked --profile runtime -p trout-rt-abi
  BIN_PATH="target/release/trout"
  RT_PATH="target/runtime/libtrout_rt.a"
else
  cargo build --locked -p trout-rt-abi -p trout-cli
  BIN_PATH="target/debug/trout"
  RT_PATH="target/debug/libtrout_rt.a"
fi

test -x "$BIN_PATH"
test -s "$RT_PATH"

STAGE_NAME="trout-v${VERSION}-${TARGET}"
STAGE_PARENT="$(mktemp -d)"
trap 'rm -rf "$STAGE_PARENT"' EXIT
STAGE="${STAGE_PARENT}/${STAGE_NAME}"

mkdir -p \
  "${STAGE}/bin" \
  "${STAGE}/lib" \
  "${STAGE}/include" \
  "${STAGE}/share/trout/std" \
  "${STAGE}/share/trout/skills/trout"

cp "$BIN_PATH" "${STAGE}/bin/trout"
chmod 755 "${STAGE}/bin/trout"
cp "$RT_PATH" "${STAGE}/lib/libtrout_rt.a"
cp crates/trout-rt-abi/include/trout_rt.h "${STAGE}/include/trout_rt.h"
cp -R std/. "${STAGE}/share/trout/std/"
cp skills/trout/SKILL.md "${STAGE}/share/trout/skills/trout/SKILL.md"
cp README.md CHANGELOG.md LICENSE-APACHE LICENSE-MIT "${STAGE}/"

mkdir -p "$OUT_DIR"
ARCHIVE_NAME="${STAGE_NAME}.tar.gz"
ARCHIVE_PATH="${OUT_DIR}/${ARCHIVE_NAME}"
tar -C "$STAGE_PARENT" -czf "$ARCHIVE_PATH" "$STAGE_NAME"

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$OUT_DIR" && sha256sum "$ARCHIVE_NAME" > "${ARCHIVE_NAME}.sha256")
else
  (cd "$OUT_DIR" && shasum -a 256 "$ARCHIVE_NAME" > "${ARCHIVE_NAME}.sha256")
fi

echo "packaged ${ARCHIVE_PATH}"
cat "${ARCHIVE_PATH}.sha256"
