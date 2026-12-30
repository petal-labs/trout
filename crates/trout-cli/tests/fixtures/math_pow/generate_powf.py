#!/usr/bin/env python3
"""Generate independent MPFR reference vectors for std::math::powf with fractional exponents (#284).

Each row is `base_bits exponent_bits expected_bits` (hex). The expected value is
`x ** y` computed by MPFR (gmpy2) directly in binary64 with subnormals, so it is correctly
rounded to nearest-even. Rows are deterministic (fixed seed). Requires `pip install gmpy2`
only when regenerating; the checked-in file is what tests use.

    python3 crates/trout-cli/tests/fixtures/math_pow/generate_powf.py          # write
    python3 crates/trout-cli/tests/fixtures/math_pow/generate_powf.py --check  # verify
"""
import math
import random
import struct
import sys
from pathlib import Path

import gmpy2

OUT = Path(__file__).resolve().parent / "powf_fractional.txt"
CTX = gmpy2.context(precision=53, emin=-1073, emax=1024, subnormalize=True, round=gmpy2.RoundToNearest)


def bits(x: float) -> int:
    return struct.unpack("<Q", struct.pack("<d", x))[0]


def ref(x: float, y: float) -> float:
    with gmpy2.context(CTX):
        return float(gmpy2.mpfr(x) ** gmpy2.mpfr(y))


def rows():
    rng = random.Random(284)
    out = []

    def add(x, y):
        out.append((x, y))

    for _ in range(600):
        add(math.exp(rng.uniform(math.log(1e-3), math.log(1e3))), rng.uniform(-30, 30))
    for x in (0.1, 0.3, 0.7, 1.2, 1.5, 2.0, 3.0, 10.0, math.e, 0.5):
        for y in (0.25, 1 / 3, 0.5, 1.5, 2.5, -0.5, -1 / 3, 0.1, 7.7, -7.7, 100.5, -100.5):
            add(x, y)
    for _ in range(300):
        k = rng.randint(1, 52)
        x = 1.0 + rng.choice((-1, 1)) * rng.randint(1, 1 << 20) * 2.0**-k
        add(x, rng.uniform(-1e7, 1e7) if rng.random() < 0.5 else rng.uniform(-300, 300))
    for _ in range(300):
        x = math.exp(rng.uniform(0.01, 25))
        add(x, rng.uniform(705.0, 712.0) / math.log(x))
        add(x, -rng.uniform(738.0, 747.0) / math.log(x))
    for _ in range(150):
        x = math.exp(-rng.uniform(0.01, 25))
        add(x, -rng.uniform(705.0, 712.0) / abs(math.log(x)))
        add(x, rng.uniform(738.0, 747.0) / abs(math.log(x)))
    for _ in range(200):
        x = -math.exp(rng.uniform(-3, 3))
        add(x, float(rng.randint(-60, 60)))
    for p in (53, 54):
        add(-1.5, float(2**p + 2))
        add(-0.999, float(2**p - 2))
    for _ in range(100):
        add(rng.uniform(1e-310, 1e-300), rng.uniform(0.9, 1.1))
    seen, uniq = set(), []
    for x, y in out:
        if (x, y) not in seen:
            seen.add((x, y))
            uniq.append((x, y))
    return [(bits(x), bits(y), bits(ref(x, y))) for x, y in uniq]


def render() -> str:
    body = "".join(f"{b:016x} {e:016x} {r:016x}\n" for b, e, r in rows())
    return "# trout powf fractional vectors v1: base_bits exponent_bits expected_bits (MPFR)\n" + body


def main() -> int:
    text = render()
    if "--check" in sys.argv:
        if OUT.read_text() != text:
            print("powf_fractional.txt is stale", file=sys.stderr)
            return 1
    else:
        OUT.write_text(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
