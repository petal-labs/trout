#!/usr/bin/env bash
# Package a Trout runtime archive and, for WASI commands, the Preview 1 CRT and libc.
set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo "usage: $0 <wasm32-wasip1|wasm32-unknown-unknown> <output-bundle-dir>" >&2
    exit 2
fi
target=$1
out=$2
case "$target" in
    wasm32-wasip1|wasm32-unknown-unknown) ;;
    *) echo "unsupported Wasm target: $target" >&2; exit 2 ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
build_dir=${CARGO_TARGET_DIR:-"$root/target"}
CARGO_ENCODED_RUSTFLAGS="-Cinstrument-coverage=off" cargo build \
    --manifest-path "$root/Cargo.toml" --locked --profile runtime -p trout-rt-abi \
    --target "$target" --target-dir "$build_dir"
mkdir -p "$out/lib"
cp "$build_dir/$target/runtime/libtrout_rt.a" "$out/lib/"
if [[ $target == wasm32-wasip1 ]]; then
    wasi_lib=$(rustc --print target-libdir --target "$target")/self-contained
    mkdir -p "$out/sysroot"
    cp -RL "$wasi_lib/." "$out/sysroot/"
fi
