#!/usr/bin/env bash
# Package a minimal, self-contained x86_64-unknown-linux-gnu sysroot + libtrout_rt.a
# bundle on a Linux x86_64 host for cross-OS linking (e.g. macOS ARM64 -> Linux x86_64).
set -euo pipefail

if [ "$#" -lt 1 ]; then
    echo "usage: $0 <output-bundle-dir>" >&2
    exit 1
fi

OUT_DIR="$1"
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="x86_64-unknown-linux-gnu"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR/lib" \
    "$OUT_DIR/sysroot/lib/x86_64-linux-gnu" \
    "$OUT_DIR/sysroot/lib64" \
    "$OUT_DIR/sysroot/usr/lib/x86_64-linux-gnu"

# 1. Build target libtrout_rt.a and capture exact native-static-libs flags
RT_TARGET_DIR="$OUT_DIR/.rt-build"
LIBS_FILE="$OUT_DIR/link-libs.txt"
CARGO_ENCODED_RUSTFLAGS="-Cinstrument-coverage=off" \
    cargo rustc \
    --manifest-path "$ROOT_DIR/crates/trout-rt-abi/Cargo.toml" \
    --locked \
    --release \
    --target "$TARGET" \
    --target-dir "$RT_TARGET_DIR" \
    -- --print "native-static-libs=$LIBS_FILE"

cp "$RT_TARGET_DIR/$TARGET/release/libtrout_rt.a" "$OUT_DIR/lib/libtrout_rt.a"
rm -rf "$RT_TARGET_DIR"

# Ensure link-libs.txt is clean single-line flags
python3 - "$LIBS_FILE" <<'PY'
import sys
p = sys.argv[1]
txt = open(p).read().strip()
open(p, "w").write(" ".join(txt.split()) + "\n")
PY

# 2. Copy minimal CRT objects, glibc linker scripts & shared libs (dereferencing symlinks
#    so the bundle is 100% portable when extracted on macOS APFS).
copy_if_exists() {
    local dst="$1"
    shift
    for f in "$@"; do
        if [ -e "$f" ]; then
            cp -L "$f" "$dst/"
        fi
    done
}

# Linker scripts (keep text intact) & static archives / CRT objects in /usr/lib/x86_64-linux-gnu
copy_if_exists "$OUT_DIR/sysroot/usr/lib/x86_64-linux-gnu" \
    /usr/lib/x86_64-linux-gnu/crt1.o \
    /usr/lib/x86_64-linux-gnu/Scrt1.o \
    /usr/lib/x86_64-linux-gnu/crti.o \
    /usr/lib/x86_64-linux-gnu/crtn.o \
    /usr/lib/x86_64-linux-gnu/libc.so \
    /usr/lib/x86_64-linux-gnu/libc_nonshared.a \
    /usr/lib/x86_64-linux-gnu/libm.so \
    /usr/lib/x86_64-linux-gnu/libmvec.a \
    /usr/lib/x86_64-linux-gnu/libpthread.a \
    /usr/lib/x86_64-linux-gnu/libdl.a \
    /usr/lib/x86_64-linux-gnu/librt.a \
    /usr/lib/x86_64-linux-gnu/libutil.a \
    /usr/lib/x86_64-linux-gnu/libgcc_s.so.1 \
    /usr/lib/x86_64-linux-gnu/libc.so.6 \
    /usr/lib/x86_64-linux-gnu/libm.so.6 \
    /usr/lib/x86_64-linux-gnu/libmvec.so.1

# Runtime shared objects referenced by /usr/lib/x86_64-linux-gnu/libc.so & libm.so scripts
copy_if_exists "$OUT_DIR/sysroot/lib/x86_64-linux-gnu" \
    /lib/x86_64-linux-gnu/libc.so.6 \
    /lib/x86_64-linux-gnu/libm.so.6 \
    /lib/x86_64-linux-gnu/libmvec.so.1 \
    /lib/x86_64-linux-gnu/libgcc_s.so.1 \
    /lib/x86_64-linux-gnu/ld-linux-x86-64.so.2

copy_if_exists "$OUT_DIR/sysroot/lib64" \
    /lib64/ld-linux-x86-64.so.2

# Copy GCC runtime directory (`crtbeginS.o`, `crtendS.o`, `libgcc.a`, `libgcc_eh.a`, `libgcc_s.so`)
GCC_LIB_DIR="$(dirname "$(gcc -print-libgcc-file-name)")"
GCC_VER="$(basename "$GCC_LIB_DIR")"
mkdir -p "$OUT_DIR/sysroot/usr/lib/gcc/x86_64-linux-gnu/$GCC_VER"
copy_if_exists "$OUT_DIR/sysroot/usr/lib/gcc/x86_64-linux-gnu/$GCC_VER" \
    "$GCC_LIB_DIR"/crtbegin*.o \
    "$GCC_LIB_DIR"/crtend*.o \
    "$GCC_LIB_DIR"/libgcc.a \
    "$GCC_LIB_DIR"/libgcc_eh.a \
    "$GCC_LIB_DIR"/libgcc_s.so \
    "$GCC_LIB_DIR"/libgcc_s.so.1

echo "Packaged x86_64-unknown-linux-gnu sysroot bundle at $OUT_DIR (GCC $GCC_VER)"
echo "link-libs: $(cat "$LIBS_FILE")"
