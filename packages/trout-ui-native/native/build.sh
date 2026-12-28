#!/bin/sh
# Builds libtrout_ui_native.a for aarch64-apple-darwin (or x86_64-apple-darwin with a third arg): the AppKit/Metal shim
# in tn.m merged with a pinned wgpu-native static archive, so one archive and
# one sha256 pin carry everything the host links.
#
#   build.sh <wgpu-native-dir> <out-dir>
#
# <wgpu-native-dir> holds lib/libwgpu_native.a and include/webgpu/ (an official
# release unpack, or a custom Metal-only build laid out the same way).
set -eu
src=$(cd "$(dirname "$0")" && pwd)
wgpu=$1
out=$2
# Target architecture: arm64 (default) or x86_64; the wgpu dir must hold the matching archive.
arch=${3:-arm64}
case "$arch" in
  arm64) triple=aarch64-apple-darwin ;;
  x86_64) triple=x86_64-apple-darwin ;;
  *) echo "unsupported arch $arch" >&2; exit 2 ;;
esac
mkdir -p "$out"
# The rect shader is the one the web host uses; embed it so both render the same WGSL.
( cd "$src/../../trout-ui/shaders" && xxd -i rect.wgsl ) \
  | sed -e 's/unsigned char rect_wgsl\[\]/static const unsigned char rect_wgsl[]/' \
        -e 's/unsigned int rect_wgsl_len/static const unsigned int rect_wgsl_len/' > "$out/rect_wgsl.h"
( cd "$src/../../trout-ui/shaders" && xxd -i glyph.wgsl ) \
  | sed -e 's/unsigned char glyph_wgsl\[\]/static const unsigned char glyph_wgsl[]/' \
        -e 's/unsigned int glyph_wgsl_len/static const unsigned int glyph_wgsl_len/' > "$out/glyph_wgsl.h"
clang -arch $arch -fobjc-arc -O2 -I"$wgpu/include" -I"$out" -c "$src/tn.m" -o "$out/tn.o"
libtool -static -D -o "$out/libtrout_ui_native.a" "$out/tn.o" "$wgpu/lib/libwgpu_native.a"
shasum -a 256 "$out/libtrout_ui_native.a" | cut -d' ' -f1 > "$out/libtrout_ui_native.a.sha256"
# Release pin: the manifest stanza that pins this exact archive. Paste it into trout.toml
# next to the archive (the archive path is package-relative); `trout build` refuses any
# archive whose sha256 differs, and `trout.lock` records the pin.
sha=$(cat "$out/libtrout_ui_native.a.sha256")
cat > "$out/ffi-native.$triple.toml" <<PIN
[ffi.native.$triple]
archive = "libtrout_ui_native.a"
sha256 = "$sha"
frameworks = ["Cocoa", "AppKit", "Metal", "QuartzCore", "Foundation", "IOKit", "CoreFoundation"]
libs = ["objc"]
PIN
# Optional Sigstore signature over the archive bytes (authenticates only; grants nothing).
if [ -n "${TROUT_SIGN_ARCHIVE:-}" ]; then
  cosign sign-blob --yes --bundle "$out/libtrout_ui_native.a.sigstore" "$out/libtrout_ui_native.a"
fi
