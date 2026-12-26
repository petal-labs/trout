"""Cross-check the two compiled Trout clients with the Python standard library."""
import binascii
import gzip
import random
import struct
import subprocess
import sys
import tempfile
import zlib


def query(binary, encode, kind, data, limit, chunk):
    # A regular file lets Trout's single read in the test client consume large
    # requests, independently of OS pipe-buffer size.
    with tempfile.TemporaryFile() as inp:
        mode = (0 if encode else 1) + (2 if chunk else 0)
        stride = struct.pack("<H", chunk) if chunk else b""
        inp.write(bytes([mode, kind]) + struct.pack("<I", limit) + stride + data)
        inp.seek(0)
        return subprocess.run(
            [binary], stdin=inp, stdout=subprocess.PIPE, check=True, timeout=30
        ).stdout


def both(encode, kind, data, limit=200_000, chunk=0):
    left, right = (query(binary, encode, kind, data, limit, chunk) for binary in sys.argv[1:])
    assert left == right, (kind, len(data), "backend disagreement")
    return left


def wrapped(data, kind, level=6, strategy=zlib.Z_DEFAULT_STRATEGY):
    compressor = zlib.compressobj(level, zlib.DEFLATED, {2: -15, 3: 15, 4: 31}[kind], 8, strategy)
    return compressor.compress(data) + compressor.flush()


def pack_bits(fields):
    value = bits = 0
    out = bytearray()
    for part, count in fields:
        value |= part << bits
        bits += count
        while bits >= 8:
            out.append(value & 255)
            value >>= 8
            bits -= 8
    if bits:
        out.append(value)
    return bytes(out)


def code(value, width):
    return (int(f"{value:0{width}b}"[::-1], 2), width)


def literal(s):
    if s < 144:
        return code(48 + s, 8)
    if s < 256:
        return code(400 + s - 144, 9)
    if s < 280:
        return code(s - 256, 7)
    return code(192 + s - 280, 8)


def reject(kind, data, error=1):
    assert both(False, kind, data) == bytes([error]), (kind, error, data[:25])


def check():
    rng = random.Random(142)
    random_bytes = bytes(rng.randrange(256) for _ in range(70_021))
    runs = (b"Trout bounded DEFLATE abc abc " * 2137) + bytes(range(256)) * 9
    dynamic = wrapped(runs, 2, 9)
    assert (dynamic[0] >> 1) & 3 == 2
    for kind, wbits in [(2, -15), (3, 15), (4, 31)]:
        for plain in [b"", b"a", bytes(range(256)), random_bytes, runs]:
            coded = both(True, kind, plain)
            assert coded[0] == 0 and zlib.decompress(coded[1:], wbits) == plain
            raw_start = {2: 1, 3: 3, 4: 11}[kind]
            if plain == runs:
                assert len(coded) < len(plain) // 8
            if plain == random_bytes:
                assert (coded[raw_start] >> 1) & 3 == 0
            for level, strategy in [(0, zlib.Z_DEFAULT_STRATEGY), (9, zlib.Z_DEFAULT_STRATEGY), (5, zlib.Z_FIXED)]:
                stream = wrapped(plain, kind, level, strategy)
                assert both(False, kind, stream, len(plain)) == b"\0" + plain, (kind, level, len(plain))
        assert both(False, kind, wrapped(runs, kind), len(runs) - 1) == b"\x03"

    # Mixed successive blocks retain the previous block's distance history.
    parts = [b"alphabet/" * 80, b"alphabet/" * 90, bytes(range(255))]
    enc = zlib.compressobj(6, zlib.DEFLATED, -15)
    mixed = b"".join(enc.compress(p) + enc.flush(zlib.Z_SYNC_FLUSH) for p in parts) + enc.flush()
    assert both(False, 2, mixed) == b"\0" + b"".join(parts)

    for wrong in [b"", b"\x07", b"\x03", b"\x01\x01\x00\0\0x", dynamic[:-1]]:
        reject(2, wrong)
    # Oversubscribed and incomplete code-length trees; repeating a previous
    # code length before any length has appeared.
    header = [(5, 3), (0, 5), (0, 5), (0, 4)]
    for lengths in [[1, 1, 1, 1], [3, 0, 0, 0], [1, 1, 0, 0]]:
        reject(2, pack_bits(header + [(n, 3) for n in lengths] + [(0, 8)]))
    for fields in [[literal(286)], [literal(257), code(0, 5)], [literal(65), literal(257), code(30, 5)]]:
        reject(2, pack_bits([(3, 3)] + fields))
    # Literal-only dynamic blocks may omit the distance alphabet completely.
    # Give code lengths 0, 1, 18 the canonical codes 0, 10, 11.
    order_widths = [0, 0, 2, 1] + [0] * 13 + [2]
    lengths = [(5, 3), (0, 5), (0, 5), (14, 4)] + [(n, 3) for n in order_widths]
    lengths += [code(3, 2), (54, 7), code(2, 2), code(3, 2), (127, 7),
                code(3, 2), (41, 7), code(2, 2), code(0, 1)]
    only_literals = pack_bits(lengths + [(0, 1), (1, 1)])
    assert zlib.decompress(only_literals, -15) == b"A"
    assert both(False, 2, only_literals, chunk=1) == b"\0A"
    # The largest allowed distance still reaches the previous block when
    # the 32 KiB history ring rotates back to its beginning.
    window = random_bytes[:32768]
    stored = b"\0" + struct.pack("<HH", len(window), 65535 ^ len(window)) + window
    final = pack_bits([(3, 3), literal(285), code(29, 5), (8191, 13), literal(256)])
    assert zlib.decompress(stored + final, -15) == window + window[:258]
    assert both(False, 2, stored + final, chunk=7999) == b"\0" + window + window[:258]
    # RFC 1950 CINFO constrains the permitted back-reference window.
    raw = pack_bits([(3, 3)] + [literal(65)] * 257 + [literal(257), code(16, 5), (0, 7), literal(256)])
    assert zlib.decompress(raw, -15) == b"A" * 260
    reject(3, bytes([8, (-8 * 256) % 31]) + raw + struct.pack(">I", zlib.adler32(b"A" * 260)))
    reject(3, b"\x78\x02\x03\x00")
    reject(3, b"\x78\x20\x00\x00\x00\x01", 5)
    z = wrapped(b"hello", 3)
    reject(3, z[:-1])
    reject(3, z[:-1] + bytes([z[-1] ^ 1]), 2)
    reject(3, z + b"x")

    # All optional RFC 1952 fields, including a verified two-byte header CRC.
    payload = b"first member"
    head = bytes.fromhex("1f8b081e0000000000ff") + b"\x03\x00ABCname\x00comment\x00"
    hcrc = struct.pack("<H", binascii.crc32(head) & 65535)
    tail = wrapped(payload, 2) + struct.pack("<II", binascii.crc32(payload), len(payload))
    first = head + hcrc + tail
    members = first + gzip.compress(b"second", mtime=0)
    assert both(False, 4, members) == b"\0first membersecond"
    assert both(False, 4, members, len(payload)) == b"\x03"
    reject(4, head + bytes([hcrc[0] ^ 1, hcrc[1]]) + tail, 2)
    reject(4, first[:-8] + bytes([first[-8] ^ 1]) + first[-7:], 2)
    reject(4, first[:-1] + bytes([first[-1] ^ 1]), 2)
    reject(4, first[:-1])
    reject(4, bytes.fromhex("1f8b08200000000000ff"))
    reject(4, bytes.fromhex("1f8b08040000000000ffff7f"))
    reject(4, bytes.fromhex("1f8b08080000000000ff") + b"unterminated")
    reject(4, first + b"x")

    # Cross update boundaries inside headers, tokens, long stored data and
    # checksums. An independent decoder can consume a non-final prefix.
    for kind, wbits in [(2, -15), (3, 15), (4, 31)]:
        for chunk, plain in [(1, b"hello hello!"), (113, runs[:3409]), (4096, random_bytes), (31, b"")]:
            encoded = both(True, kind, plain, chunk=chunk)
            assert encoded[0] == 0 and zlib.decompress(encoded[1:], wbits) == plain
            if len(plain) > chunk:
                consumer = zlib.decompressobj(wbits)
                assert consumer.decompress(encoded[1:-9]) and not consumer.eof
        for compressed, chunk, plain in [
            (wrapped(b"hello", kind), 1, b"hello"),
            (wrapped(runs, kind), 3, runs),
            (wrapped(random_bytes, kind, level=0), 1703, random_bytes),
        ]:
            assert both(False, kind, compressed, len(plain), chunk) == b"\0" + plain
            assert both(False, kind, compressed[:-1], len(plain), chunk) == b"\x01"
    assert both(False, 4, members, chunk=1) == b"\0first membersecond"
    # Optional header fields may exceed the decoder's staging buffer.
    long_head = bytes.fromhex("1f8b080e0000000000ff") + struct.pack("<H", 2049) + b"x" * 2049 + b"n" * 1701 + b"\0"
    long_member = long_head + struct.pack("<H", binascii.crc32(long_head) & 65535) + tail
    assert both(False, 4, long_member, chunk=67) == b"\0" + payload


if __name__ == "__main__":
    check()
