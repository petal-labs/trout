"""Cross-read standard wire streams when the corresponding system library is installed.

The fixed LZ4, Zstandard and Brotli reference vectors in compression.tr also run
on installations without shared libraries (including the Wasm runners).
"""
import ctypes as c
import ctypes.util
import random
import subprocess
import sys
import tempfile


def library(name):
    path = ctypes.util.find_library(name)
    return c.CDLL(path) if path else None


def trout(kind, decode, data):
    with tempfile.TemporaryFile() as source, tempfile.TemporaryFile() as dest:
        source.write(bytes((kind, int(decode))) + data)
        source.seek(0)
        subprocess.run([sys.argv[1]], stdin=source, stdout=dest, check=True)
        dest.seek(0)
        return dest.read()


def frame_decode(lib, data, size):
    context = c.c_void_p()
    assert lib.LZ4F_createDecompressionContext(c.byref(context), 100) == 0
    src, dest = c.create_string_buffer(data), c.create_string_buffer(max(1, size))
    at = written = 0
    try:
        while True:
            ins, outs = c.c_size_t(len(data) - at), c.c_size_t(size - written)
            hint = lib.LZ4F_decompress(context, c.byref(dest, written), c.byref(outs),
                                       c.byref(src, at), c.byref(ins), None)
            assert hint >= 0
            at += ins.value
            written += outs.value
            if hint == 0 and at == len(data):
                break
            assert ins.value or outs.value
        assert written == size
        return dest.raw[:size]
    finally:
        lib.LZ4F_freeDecompressionContext(context)


def compare(plain):
    lz4, zstd = library("lz4"), library("zstd")
    br_enc, br_dec = library("brotlienc"), library("brotlidec")
    size = len(plain)
    out = c.create_string_buffer(2 * size + 1024)
    decoded = c.create_string_buffer(max(1, size))
    if lz4:
        count = lz4.LZ4_compress_default(plain, out, size, len(out))
        assert count > 0 and trout(0, True, out.raw[:count]) == plain
        wire = trout(0, False, plain)
        assert lz4.LZ4_decompress_safe(wire, decoded, len(wire), size) == size
        assert decoded.raw[:size] == plain
        count = lz4.LZ4F_compressFrame(out, len(out), plain, size, None)
        assert count > 0 and trout(1, True, out.raw[:count]) == plain
        assert frame_decode(lz4, trout(1, False, plain), size) == plain
    if zstd:
        count = zstd.ZSTD_compress(out, len(out), plain, size, 5)
        assert count > 0 and trout(5, True, out.raw[:count]) == plain
        wire = trout(5, False, plain)
        assert zstd.ZSTD_decompress(decoded, size, wire, len(wire)) == size
        assert decoded.raw[:size] == plain
    if br_enc and br_dec:
        count = c.c_size_t(len(out))
        assert br_enc.BrotliEncoderCompress(5, 20, 0, size, plain, c.byref(count), out) == 1
        assert trout(6, True, out.raw[:count.value]) == plain
        wire, n = trout(6, False, plain), c.c_size_t(size)
        assert br_dec.BrotliDecoderDecompress(len(wire), wire, c.byref(n), decoded) == 1
        assert n.value == size and decoded.raw[:size] == plain


for payload in [b"", b"x", b"x" * 150001, random.Random(129).randbytes(150001)]:
    compare(payload)
