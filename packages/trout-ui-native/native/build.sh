#!/bin/sh
# Builds libtrout_ui_native.a for aarch64-apple-darwin: the AppKit/Metal shim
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
mkdir -p "$out"
# The rect shader is the one the web host uses; embed it so both render the same WGSL.
( cd "$src/../../trout-ui/shaders" && xxd -i rect.wgsl ) \
  | sed -e 's/unsigned char rect_wgsl\[\]/static const unsigned char rect_wgsl[]/' \
        -e 's/unsigned int rect_wgsl_len/static const unsigned int rect_wgsl_len/' > "$out/rect_wgsl.h"
( cd "$src/../../trout-ui/shaders" && xxd -i glyph.wgsl ) \
  | sed -e 's/unsigned char glyph_wgsl\[\]/static const unsigned char glyph_wgsl[]/' \
        -e 's/unsigned int glyph_wgsl_len/static const unsigned int glyph_wgsl_len/' > "$out/glyph_wgsl.h"
clang -arch arm64 -fobjc-arc -O2 -I"$wgpu/include" -I"$out" -c "$src/tn.m" -o "$out/tn.o"
libtool -static -o "$out/libtrout_ui_native.a" "$out/tn.o" "$wgpu/lib/libwgpu_native.a"
shasum -a 256 "$out/libtrout_ui_native.a" | cut -d' ' -f1 > "$out/libtrout_ui_native.a.sha256"
