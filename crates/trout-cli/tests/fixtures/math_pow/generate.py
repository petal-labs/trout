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
import struct
import sys
from fractions import Fraction
from pathlib import Path

VERSION = 1
BASES = [0.1, 0.3, 0.7, 0.9, 1.01, 1.1, 1.2, 1.5, 3.0, 10.0]
EXPONENTS = range(-200, 201)
HERE = Path(__file__).resolve().parent
OUT = HERE / "vectors.txt"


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
    if "--check" in sys.argv:
        if OUT.read_text() != text:
            print("vectors.txt is stale", file=sys.stderr)
            return 1
    else:
        OUT.write_text(text)
    if "--mpfr" in sys.argv:
        mpfr_check()
    return 0


if __name__ == "__main__":
    sys.exit(main())
