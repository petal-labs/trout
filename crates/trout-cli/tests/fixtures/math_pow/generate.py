#!/usr/bin/env python3
"""Generate the independent reference vectors for std::math::powi / powf (issue #281).

Each row is `base_bits exponent expected_bits` (hex bits, decimal exponent). The expected value
is the exact rational power of the binary64 base, rounded once to nearest-even (Python's
Fraction -> float conversion is correctly rounded). Output is deterministic.

    python3 crates/trout-cli/tests/fixtures/math_pow/generate.py            # write vectors.txt
    python3 crates/trout-cli/tests/fixtures/math_pow/generate.py --check    # verify the file
    python3 crates/trout-cli/tests/fixtures/math_pow/generate.py --mpfr     # also cross-check
                                                                            # with gmpy2/MPFR

The MPFR cross-check is offline and optional (`pip install gmpy2`); normal builds and tests
never need it.
"""
import hashlib
import math
import struct
import sys
from decimal import Decimal, localcontext
from fractions import Fraction
from pathlib import Path

VERSION = 1
BASES = [0.1, 0.3, 0.7, 0.9, 1.01, 1.1, 1.2, 1.5, 3.0, 10.0]
EXPONENTS = range(-200, 201)
HERE = Path(__file__).resolve().parent
OUT = HERE / "vectors.txt"
EDGES_OUT = HERE / "powi_edges.txt"
I64_MIN, I64_MAX = -(1 << 63), (1 << 63) - 1
NAN_BITS = 0x7FF8000000000000


def bits(x: float) -> int:
    return struct.unpack("<Q", struct.pack("<d", x))[0]


def exact_pow(x: float, n: int) -> float:
    return float(Fraction(x) ** n)


def rows():
    for b in BASES:
        for n in EXPONENTS:
            yield bits(b), n, bits(exact_pow(b, n))


def render() -> str:
    body = "".join(f"{b:016x} {n} {r:016x}\n" for b, n, r in rows())
    digest = hashlib.sha256(body.encode()).hexdigest()
    header = (
        f"# trout math pow vectors v{VERSION}: base_bits exponent expected_bits\n"
        f"# bases={BASES} exponents=-200..=200 rows={len(BASES) * len(EXPONENTS)}\n"
        f"# regenerate: python3 crates/trout-cli/tests/fixtures/math_pow/generate.py\n"
        f"# body-sha256: {digest}\n"
    )
    return header + body


def from_bits(b: int) -> float:
    return struct.unpack("<d", struct.pack("<Q", b))[0]


def special_powi(x: float, n: int):
    """Reference for zero, infinity and NaN bases (IEEE-754 pown semantics); None if finite."""
    if n == 0:
        return 1.0
    if math.isnan(x):
        return from_bits(NAN_BITS)
    odd = n & 1 == 1
    neg = math.copysign(1.0, x) < 0 and odd
    if x == 0.0:
        mag = math.inf if n < 0 else 0.0
    elif math.isinf(x):
        mag = 0.0 if n < 0 else math.inf
    elif abs(x) == 1.0:
        mag = 1.0
    else:
        return None
    return -mag if neg else mag


def exact_powi(x: float, n: int) -> float:
    """Correctly rounded x**n for finite non-trivial x and any 64-bit n (independent of Trout)."""
    ax = abs(x)
    neg = x < 0 and n & 1 == 1
    if abs(n) <= 4096:
        try:
            r = float(Fraction(ax) ** n)
        except OverflowError:
            r = math.inf
    else:
        with localcontext() as ctx:
            ctx.prec = 160
            ctx.Emax = 10**9
            ctx.Emin = -(10**9)
            z = Decimal(ax).ln() * n
            if z > 800:
                r = math.inf
            elif z < -800:
                r = 0.0
            else:
                r = float(z.exp())
    return -r if neg else r


def edge_bases():
    ulp1 = 2.0**-52
    named = [
        2.0, 3.0, 10.0, 0.5, 0.1, 0.7, 1.5, 1e-5, 1e5, math.pi,
        1 + ulp1, 1 - ulp1 / 2, 1 + 2.0**-40, 1 - 2.0**-40, 1 + 2.0**-30, 1 - 2.0**-30,
        1 + 2.0**-27, 1 - 2.0**-27, 1 + 3 * ulp1, 1 - 5 * ulp1 / 2,
        5e-324, 1e-310, 2.2250738585072014e-308, 1.7976931348623157e308, 1e154, 1e-154,
        1.0000001, 0.9999999, 4.0, 0.25,
    ]
    return named + [-b for b in named[:10] + [1 + ulp1, 1 - ulp1 / 2, 5e-324, 1.7976931348623157e308]]


def edge_exponents(x: float):
    fixed = [
        -12, -11, -10, -9, -8, -7, -6, -5, -4, -3, -2, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        -100, 100, -199, 199, -511, 511, -1023, 1023, -1024, 1024, -1074, 1074, -2000, 2000,
        -4095, 4095, 4096, -4096, 4097, -4097, 100003, -100003, (1 << 20) + 1, -(1 << 20) - 1,
        (1 << 30) + 1, -(1 << 30) - 1, (1 << 39) + 1, (1 << 40) - 1, 1 << 40, (1 << 40) + 1,
        -(1 << 40), -(1 << 40) - 1, (1 << 41) + 3, 1 << 45, (1 << 52) + 1, 1 << 52,
        (1 << 53) - 1, 1 << 53, (1 << 53) + 1, -((1 << 53) + 1), (1 << 60) + 7, (1 << 62) + 1,
        I64_MAX, I64_MAX - 1, I64_MIN, I64_MIN + 1, I64_MIN + 2,
    ]
    out = set(fixed)
    ax = abs(x)
    if ax != 1.0 and ax != 0.0:
        lx = abs(Decimal(ax).ln())
        # Exponents whose result lands on the overflow, normal/subnormal and underflow boundaries.
        for target in (709.78, 708.4, 745.13, 744.4, 740.0, 700.0):
            n = int(Decimal(target) / lx)
            for d in range(-2, 3):
                m = n + d
                if m != 0 and abs(m) <= I64_MAX:
                    out.add(m)
                    out.add(-m)
    return sorted(m for m in out if I64_MIN <= m <= I64_MAX)


def edge_rows():
    rows = []
    for x in edge_bases():
        for n in edge_exponents(x):
            rows.append((bits(x), n, bits(exact_powi(x, n))))
    for b in (0.0, -0.0, math.inf, -math.inf, 1.0, -1.0, math.nan):
        for n in (0, 1, -1, 2, -2, 3, -3, 4, -4, 5, -5, 1 << 53, (1 << 53) + 1, -((1 << 53) + 1),
                  I64_MAX, I64_MAX - 1, I64_MIN, I64_MIN + 1):
            x = b if not math.isnan(b) else from_bits(NAN_BITS)
            rows.append((bits(x), n, bits(special_powi(x, n))))
    # Distinct rows only, deterministic order.
    return sorted(set(rows), key=lambda r: (r[0], r[1]))


def render_edges() -> str:
    rows = edge_rows()
    body = "".join(f"{b:016x} {n} {r:016x}\n" for b, n, r in rows)
    digest = hashlib.sha256(body.encode()).hexdigest()
    header = (
        f"# trout powi edge vectors v1: base_bits exponent expected_bits\n"
        f"# rows={len(rows)} (extrema, subnormal/overflow boundaries, huge exponents, specials)\n"
        f"# regenerate: python3 crates/trout-cli/tests/fixtures/math_pow/generate.py\n"
        f"# body-sha256: {digest}\n"
    )
    return header + body


def mpfr_edges_check() -> None:
    import gmpy2

    ctx = gmpy2.get_context()
    ctx.precision = 400
    ctx.emin, ctx.emax = -(1 << 40), 1 << 40
    for b, n, r in edge_rows():
        x = from_bits(b)
        if special_powi(x, n) is not None:
            continue
        v = gmpy2.mpfr(abs(x)) ** n
        if gmpy2.is_zero(v) or v < gmpy2.mpfr(2) ** -1100:
            got = 0.0
        elif gmpy2.is_infinite(v) or v > gmpy2.mpfr(2) ** 1025:
            got = math.inf
        else:
            num, den = v.as_integer_ratio()
            try:
                got = float(Fraction(num, den))
            except OverflowError:
                got = math.inf
        if x < 0 and n & 1 == 1:
            got = -got
        assert bits(got) == r, f"MPFR disagrees for {x!r}^{n}: {bits(got):016x} != {r:016x}"
    print("MPFR edge cross-check ok")


def mpfr_check() -> None:
    import gmpy2

    ctx = gmpy2.get_context()
    ctx.precision = 53
    ctx.emin, ctx.emax = -1073, 1024  # binary64 including subnormals
    for b, n, r in rows():
        x = struct.unpack("<d", struct.pack("<Q", b))[0]
        got = bits(float(gmpy2.mpfr(x) ** n))
        assert got == r, f"MPFR disagrees for {x!r}^{n}: {got:016x} != {r:016x}"
    print("MPFR cross-check ok")


def main() -> int:
    text = render()
    edges = render_edges()
    if "--check" in sys.argv:
        if OUT.read_text() != text:
            print("vectors.txt is stale", file=sys.stderr)
            return 1
        if EDGES_OUT.read_text() != edges:
            print("powi_edges.txt is stale", file=sys.stderr)
            return 1
    else:
        OUT.write_text(text)
        EDGES_OUT.write_text(edges)
    if "--mpfr" in sys.argv:
        mpfr_check()
        mpfr_edges_check()
    return 0


if __name__ == "__main__":
    sys.exit(main())
