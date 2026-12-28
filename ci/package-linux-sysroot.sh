#!/usr/bin/env bash
# Package a minimal, self-contained Linux glibc sysroot + libtrout_rt.a bundle on a
# native Linux host of the same architecture, for cross-OS linking
# (e.g. macOS ARM64 -> Linux x86_64 or Linux ARM64).
# The target triple defaults to x86_64-unknown-linux-gnu.
set -euo pipefail

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    echo "usage: $0 <output-bundle-dir> [target-triple]" >&2
    exit 1
fi

OUT_DIR="$1"
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="${2:-x86_64-unknown-linux-gnu}"
case "$TARGET" in
    x86_64-unknown-linux-gnu)
        MULTIARCH="x86_64-linux-gnu"
        DYNAMIC_LOADER="ld-linux-x86-64.so.2"
        LOADER_DIR="lib64"
        ;;
    aarch64-unknown-linux-gnu)
        MULTIARCH="aarch64-linux-gnu"
        DYNAMIC_LOADER="ld-linux-aarch64.so.1"
        LOADER_DIR="lib"
        ;;
    *)
        echo "unsupported Linux target triple: $TARGET" >&2
        exit 1
        ;;
esac

HOST_ARCH="$(uname -m)"
if [ "${TARGET%%-*}" != "$HOST_ARCH" ]; then
    echo "error: $TARGET bundle must be packaged on a ${TARGET%%-*} Linux host (this host is $HOST_ARCH)" >&2
    exit 1
fi

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR/lib" \
    "$OUT_DIR/sysroot/lib/$MULTIARCH" \
    "$OUT_DIR/sysroot/$LOADER_DIR" \
    "$OUT_DIR/sysroot/usr/lib/$MULTIARCH"

# 1. Build target libtrout_rt.a and capture exact native-static-libs flags
RT_TARGET_DIR="$OUT_DIR/.rt-build"
LIBS_FILE="$OUT_DIR/link-libs.txt"
CARGO_ENCODED_RUSTFLAGS="-Cinstrument-coverage=off" \
    cargo rustc \
    --manifest-path "$ROOT_DIR/crates/trout-rt-abi/Cargo.toml" \
    --locked \
    --profile runtime \
    --target "$TARGET" \
    --target-dir "$RT_TARGET_DIR" \
    -- --print "native-static-libs=$LIBS_FILE"

cp "$RT_TARGET_DIR/$TARGET/runtime/libtrout_rt.a" "$OUT_DIR/lib/libtrout_rt.a"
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

# Linker scripts (keep text intact) & static archives / CRT objects in /usr/lib/$MULTIARCH
copy_if_exists "$OUT_DIR/sysroot/usr/lib/$MULTIARCH" \
    /usr/lib/$MULTIARCH/crt1.o \
    /usr/lib/$MULTIARCH/Scrt1.o \
    /usr/lib/$MULTIARCH/crti.o \
    /usr/lib/$MULTIARCH/crtn.o \
    /usr/lib/$MULTIARCH/libc.so \
    /usr/lib/$MULTIARCH/libc_nonshared.a \
    /usr/lib/$MULTIARCH/libm.so \
    /usr/lib/$MULTIARCH/libmvec.a \
    /usr/lib/$MULTIARCH/libpthread.a \
    /usr/lib/$MULTIARCH/libdl.a \
    /usr/lib/$MULTIARCH/librt.a \
    /usr/lib/$MULTIARCH/libutil.a \
    /usr/lib/$MULTIARCH/libgcc_s.so.1 \
    /usr/lib/$MULTIARCH/libc.so.6 \
    /usr/lib/$MULTIARCH/libm.so.6 \
    /usr/lib/$MULTIARCH/libmvec.so.1

# Runtime shared objects referenced by /usr/lib/$MULTIARCH/libc.so & libm.so scripts
copy_if_exists "$OUT_DIR/sysroot/lib/$MULTIARCH" \
    /lib/$MULTIARCH/libc.so.6 \
    /lib/$MULTIARCH/libm.so.6 \
    /lib/$MULTIARCH/libmvec.so.1 \
    /lib/$MULTIARCH/libgcc_s.so.1 \
    "/lib/$MULTIARCH/$DYNAMIC_LOADER"

copy_if_exists "$OUT_DIR/sysroot/$LOADER_DIR" \
    "/$LOADER_DIR/$DYNAMIC_LOADER"

# Copy GCC runtime directory (`crtbeginS.o`, `crtendS.o`, `libgcc.a`, `libgcc_eh.a`, `libgcc_s.so`)
GCC_LIB_DIR="$(dirname "$(gcc -print-libgcc-file-name)")"
GCC_VER="$(basename "$GCC_LIB_DIR")"
mkdir -p "$OUT_DIR/sysroot/usr/lib/gcc/$MULTIARCH/$GCC_VER"
copy_if_exists "$OUT_DIR/sysroot/usr/lib/gcc/$MULTIARCH/$GCC_VER" \
    "$GCC_LIB_DIR"/crtbegin*.o \
    "$GCC_LIB_DIR"/crtend*.o \
    "$GCC_LIB_DIR"/libgcc.a \
    "$GCC_LIB_DIR"/libgcc_eh.a \
    "$GCC_LIB_DIR"/libgcc_s.so \
    "$GCC_LIB_DIR"/libgcc_s.so.1

echo "Packaged $TARGET sysroot bundle at $OUT_DIR (GCC $GCC_VER)"
echo "link-libs: $(cat "$LIBS_FILE")"
