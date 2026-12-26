#!/usr/bin/env bash
# Smoke-test a packaged Trout release archive in a clean directory with Cargo removed from PATH.
# Usage: bash ci/smoke-release-archive.sh <archive.tar.gz>
set -euo pipefail

ARCHIVE="${1:?usage: smoke-release-archive.sh <archive.tar.gz>}"
ARCHIVE="$(cd "$(dirname "$ARCHIVE")" && pwd)/$(basename "$ARCHIVE")"

SHA_FILE="${ARCHIVE}.sha256"
if [[ -f "$SHA_FILE" ]]; then
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$(dirname "$ARCHIVE")" && sha256sum -c "$(basename "$SHA_FILE")")
  else
    (cd "$(dirname "$ARCHIVE")" && shasum -a 256 -c "$(basename "$SHA_FILE")")
  fi
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

tar -xzf "$ARCHIVE" -C "$WORK"
PREFIX="$(find "$WORK" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
test -x "${PREFIX}/bin/trout"
test -s "${PREFIX}/lib/libtrout_rt.a"
test -s "${PREFIX}/include/trout_rt.h"
test -s "${PREFIX}/share/trout/std/str.tr"
test -s "${PREFIX}/share/trout/std/unicode/LICENSE.txt"
test -s "${PREFIX}/share/trout/skills/trout/SKILL.md"
test -s "${PREFIX}/LICENSE-APACHE"
test -s "${PREFIX}/LICENSE-MIT"

# Build a clean PATH containing standard system tools + the extracted Trout bin,
# explicitly stripping any ~/.cargo/bin or rustup toolchain paths so Cargo cannot be invoked.
CLEAN_PATH="${PREFIX}/bin"
IFS=':' read -ra PARTS <<< "$PATH"
for p in "${PARTS[@]}"; do
  case "$p" in
    *cargo*|*rustup*) continue ;;
    "") continue ;;
    *) CLEAN_PATH="${CLEAN_PATH}:${p}" ;;
  esac
done

export PATH="$CLEAN_PATH"
unset CARGO RUSTC CARGO_HOME RUSTUP_HOME TROUT_STD_PATH

if command -v cargo >/dev/null 2>&1; then
  echo "note: system cargo still present at $(command -v cargo); trout archive runs independently"
fi

cd "$WORK"
trout --version
trout doctor --json | python3 -c '
import json, sys
d = json.load(sys.stdin)
assert d["ok"] is True, d
assert d["stdlib"]["source"] == "prefix/share/trout/std", d["stdlib"]
assert d["runtime_archive"]["external_path"].endswith("lib/libtrout_rt.a"), d["runtime_archive"]
print("doctor ok:", d["version"], d["host_target"], d["thin_lto"])
'

cat > unicode_smoke.tr <<'EOF'
use std::unicode

fn main() -> i64 ! IO {
    println(unicode::str_width("猫é"))
    0
}
EOF
test "$(trout run unicode_smoke.tr)" = "3"

trout new smoke_app
trout fmt --check smoke_app/src/main.tr
trout verify --json --manifest smoke_app/trout.toml
trout test --json --manifest smoke_app/trout.toml
trout doc --format html -o smoke_app/doc --manifest smoke_app/trout.toml
test -s smoke_app/doc/index.html
trout build --bin --release --lto=thin -o smoke_app/smoke_bin --manifest smoke_app/trout.toml
OUT="$(./smoke_app/smoke_bin)"
test "$OUT" = "smoke_app:100"
echo "clean-runner archive smoke test passed: output=${OUT}"
